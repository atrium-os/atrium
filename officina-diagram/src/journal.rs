//! Crash-safe autosave journal for `officina-diagram` (`docs/spec/officina-diagram.md` §5.2).
//!
//! Appends CRC-protected [`JournalRecord`] entries (`Run`, `Undo`, `Redo`, `Saved`)
//! through [`officina_core::journal`] and replays them deterministically over a base
//! [`Diagram`], stopping cleanly at any torn tail record.

use std::io::{self, Write};

use officina_core::history::History;
use officina_core::journal::{self, JournalWriter};
use officina_core::wire::{Reader, WireError, Writer};

use crate::model::*;
use crate::native::{
    read_bool, read_cell, read_comment_author, read_comment_entry, read_connect, read_f64,
    read_guide, read_layer, read_line1d, read_master, read_opt_u32, read_page, read_page_routing,
    read_shape, read_shape_style, read_shape_text, read_theme, read_xform, write_bool, write_cell,
    write_comment_author, write_comment_entry, write_connect, write_guide, write_layer,
    write_line1d, write_master, write_opt_u32, write_page, write_page_routing, write_shape,
    write_shape_style, write_shape_text, write_theme, write_xform,
};
use crate::ops::DiagramOp;

const MAX_OPS_PER_RECORD: usize = 65_536;

/// One record persisted to the autosave journal.
#[derive(Debug, Clone, PartialEq)]
pub enum JournalRecord {
    Run { label: String, ops: Vec<DiagramOp> },
    Undo,
    Redo,
    Saved,
}

/// Appends [`JournalRecord`]s to a writer with CRC-32 framing.
pub struct DiagramJournal<W: Write> {
    inner: JournalWriter<W>,
}

impl<W: Write> DiagramJournal<W> {
    pub fn new(out: W) -> Self {
        DiagramJournal { inner: JournalWriter::new(out) }
    }

    pub fn append(&mut self, rec: &JournalRecord) -> io::Result<()> {
        let mut w = Writer::new();
        encode_record(&mut w, rec);
        self.inner.append(&w.into_bytes())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    pub fn into_inner(self) -> W {
        self.inner.into_inner()
    }
}

/// Outcome of replaying a journal over a base document.
#[derive(Debug)]
pub struct ReplayOutcome {
    pub doc: Diagram,
    pub history: History<DiagramOp>,
    pub replayed_records: usize,
    pub torn_bytes: usize,
    pub dirty: bool,
}

/// Replays valid journal records over `base`, stopping cleanly at the first torn
/// or corrupt record so partial crashes never lose prior committed edits.
pub fn replay(base: &Diagram, journal_bytes: &[u8]) -> ReplayOutcome {
    let raw = journal::read(journal_bytes);
    let mut doc = base.clone();
    let mut history = History::new();
    let mut replayed = 0usize;
    let mut dirty = false;

    for payload in raw.records {
        let mut r = Reader::new(payload);
        let Ok(rec) = decode_record(&mut r) else {
            break;
        };
        match rec {
            JournalRecord::Run { label, ops } => {
                history.run(&mut doc, &label, ops);
                dirty = true;
            }
            JournalRecord::Undo => {
                if history.undo(&mut doc).is_some() {
                    dirty = true;
                }
            }
            JournalRecord::Redo => {
                if history.redo(&mut doc).is_some() {
                    dirty = true;
                }
            }
            JournalRecord::Saved => {
                dirty = false;
            }
        }
        replayed += 1;
    }

    ReplayOutcome {
        doc,
        history,
        replayed_records: replayed,
        torn_bytes: raw.torn_bytes,
        dirty,
    }
}

pub fn encode_record(w: &mut Writer, rec: &JournalRecord) {
    match rec {
        JournalRecord::Run { label, ops } => {
            w.u8(1);
            w.str(label);
            w.var(ops.len() as u64);
            for op in ops {
                encode_op(w, op);
            }
        }
        JournalRecord::Undo => w.u8(2),
        JournalRecord::Redo => w.u8(3),
        JournalRecord::Saved => w.u8(4),
    }
}

pub fn decode_record(r: &mut Reader<'_>) -> Result<JournalRecord, WireError> {
    match r.u8()? {
        1 => {
            let label = r.str("journal.label", MAX_NAME_BYTES as u64)?.into();
            let n = r.count("journal.ops", MAX_OPS_PER_RECORD as u64, 1)?;
            let mut ops = Vec::with_capacity(n);
            for _ in 0..n {
                ops.push(decode_op(r)?);
            }
            Ok(JournalRecord::Run { label, ops })
        }
        2 => Ok(JournalRecord::Undo),
        3 => Ok(JournalRecord::Redo),
        4 => Ok(JournalRecord::Saved),
        _ => Err(WireError::Invalid("journal_record")),
    }
}

pub fn encode_op(w: &mut Writer, op: &DiagramOp) {
    match op {
        DiagramOp::Noop => w.u8(0),
        DiagramOp::InsertShape { page_id, shape, parent, z_index } => {
            w.u8(1);
            w.u32(*page_id);
            write_shape(w, shape);
            write_opt_u32(w, *parent);
            w.var(*z_index as u64);
        }
        DiagramOp::RemoveShape { page_id, shape_id } => {
            w.u8(2);
            w.u32(*page_id);
            w.u32(*shape_id);
        }
        DiagramOp::SetShape { page_id, shape } => {
            w.u8(3);
            w.u32(*page_id);
            write_shape(w, shape);
        }
        DiagramOp::SetShapeXform { page_id, shape_id, xform } => {
            w.u8(4);
            w.u32(*page_id);
            w.u32(*shape_id);
            write_xform(w, xform);
        }
        DiagramOp::SetShapeLine1D { page_id, shape_id, line_1d } => {
            w.u8(5);
            w.u32(*page_id);
            w.u32(*shape_id);
            match line_1d {
                None => w.u8(0),
                Some(l) => {
                    w.u8(1);
                    write_line1d(w, l);
                }
            }
        }
        DiagramOp::SetShapeStyle { page_id, shape_id, style } => {
            w.u8(6);
            w.u32(*page_id);
            w.u32(*shape_id);
            write_shape_style(w, style);
        }
        DiagramOp::SetShapeText { page_id, shape_id, text } => {
            w.u8(7);
            w.u32(*page_id);
            w.u32(*shape_id);
            write_shape_text(w, text);
        }
        DiagramOp::SetShapeCell { page_id, shape_id, name, cell } => {
            w.u8(8);
            w.u32(*page_id);
            w.u32(*shape_id);
            w.str(name);
            match cell {
                None => w.u8(0),
                Some(c) => {
                    w.u8(1);
                    write_cell(w, c);
                }
            }
        }
        DiagramOp::SetShapeLayerMembers { page_id, shape_id, layers } => {
            w.u8(9);
            w.u32(*page_id);
            w.u32(*shape_id);
            w.var(layers.len() as u64);
            for &l in layers {
                w.u32(l);
            }
        }
        DiagramOp::ReorderTopLevel { page_id, shape_id, to_index } => {
            w.u8(10);
            w.u32(*page_id);
            w.u32(*shape_id);
            w.var(*to_index as u64);
        }
        DiagramOp::InsertConnect { page_id, index, connect } => {
            w.u8(11);
            w.u32(*page_id);
            w.var(*index as u64);
            write_connect(w, connect);
        }
        DiagramOp::RemoveConnect { page_id, index } => {
            w.u8(12);
            w.u32(*page_id);
            w.var(*index as u64);
        }
        DiagramOp::AddPage { index, page } => {
            w.u8(13);
            w.var(*index as u64);
            write_page(w, page);
        }
        DiagramOp::RemovePage { index } => {
            w.u8(14);
            w.var(*index as u64);
        }
        DiagramOp::SetPageMeta {
            page_id,
            name,
            width_in,
            height_in,
            is_background,
            back_page,
            auto_expand,
            grid_spacing_in,
            routing,
        } => {
            w.u8(15);
            w.u32(*page_id);
            w.str(name);
            w.f64(*width_in);
            w.f64(*height_in);
            write_bool(w, *is_background);
            write_opt_u32(w, *back_page);
            write_bool(w, *auto_expand);
            w.f64(*grid_spacing_in);
            write_page_routing(w, routing);
        }
        DiagramOp::SetLayer { page_id, layer } => {
            w.u8(16);
            w.u32(*page_id);
            write_layer(w, layer);
        }
        DiagramOp::RemoveLayer { page_id, layer_id } => {
            w.u8(17);
            w.u32(*page_id);
            w.u32(*layer_id);
        }
        DiagramOp::AddMaster { index, master } => {
            w.u8(18);
            w.var(*index as u64);
            write_master(w, master);
        }
        DiagramOp::RemoveMaster { index } => {
            w.u8(19);
            w.var(*index as u64);
        }
        DiagramOp::SetNextId { next_id } => {
            w.u8(20);
            w.u32(*next_id);
        }
        DiagramOp::SetTheme { theme } => {
            w.u8(21);
            write_theme(w, theme);
        }
        DiagramOp::AddComment { index, comment } => {
            w.u8(22);
            w.var(*index as u64);
            write_comment_entry(w, comment);
        }
        DiagramOp::EditComment { comment_id, text } => {
            w.u8(23);
            w.u32(*comment_id);
            w.str(text);
        }
        DiagramOp::SetCommentResolved { comment_id, resolved } => {
            w.u8(24);
            w.u32(*comment_id);
            write_bool(w, *resolved);
        }
        DiagramOp::DeleteComment { comment_id } => {
            w.u8(25);
            w.u32(*comment_id);
        }
        DiagramOp::SetCommentAuthor { author } => {
            w.u8(26);
            write_comment_author(w, author);
        }
        DiagramOp::RemoveCommentAuthor { author_id } => {
            w.u8(27);
            w.u32(*author_id);
        }
        DiagramOp::SetGuide { page_id, guide } => {
            w.u8(28);
            w.u32(*page_id);
            write_guide(w, guide);
        }
        DiagramOp::RemoveGuide { page_id, guide_id } => {
            w.u8(29);
            w.u32(*page_id);
            w.u32(*guide_id);
        }
        DiagramOp::SetMaster { master } => {
            w.u8(30);
            write_master(w, master);
        }
    }
}

pub fn decode_op(r: &mut Reader<'_>) -> Result<DiagramOp, WireError> {
    match r.u8()? {
        0 => Ok(DiagramOp::Noop),
        1 => Ok(DiagramOp::InsertShape {
            page_id: r.u32()?,
            shape: Box::new(read_shape(r)?),
            parent: read_opt_u32(r)?,
            z_index: r.len("z_index", MAX_SHAPES_PER_PAGE as u64)?,
        }),
        2 => Ok(DiagramOp::RemoveShape { page_id: r.u32()?, shape_id: r.u32()? }),
        3 => Ok(DiagramOp::SetShape { page_id: r.u32()?, shape: Box::new(read_shape(r)?) }),
        4 => Ok(DiagramOp::SetShapeXform {
            page_id: r.u32()?,
            shape_id: r.u32()?,
            xform: read_xform(r)?,
        }),
        5 => {
            let page_id = r.u32()?;
            let shape_id = r.u32()?;
            let line_1d = match r.u8()? {
                0 => None,
                1 => Some(read_line1d(r)?),
                _ => return Err(WireError::Invalid("opt_line1d")),
            };
            Ok(DiagramOp::SetShapeLine1D { page_id, shape_id, line_1d })
        }
        6 => Ok(DiagramOp::SetShapeStyle {
            page_id: r.u32()?,
            shape_id: r.u32()?,
            style: Box::new(read_shape_style(r)?),
        }),
        7 => Ok(DiagramOp::SetShapeText {
            page_id: r.u32()?,
            shape_id: r.u32()?,
            text: Box::new(read_shape_text(r)?),
        }),
        8 => {
            let page_id = r.u32()?;
            let shape_id = r.u32()?;
            let name = r.str("cell.name", MAX_NAME_BYTES as u64)?.into();
            let cell = match r.u8()? {
                0 => None,
                1 => Some(read_cell(r)?),
                _ => return Err(WireError::Invalid("opt_cell")),
            };
            Ok(DiagramOp::SetShapeCell { page_id, shape_id, name, cell })
        }
        9 => {
            let page_id = r.u32()?;
            let shape_id = r.u32()?;
            let n = r.count("layers", MAX_LAYERS as u64, 4)?;
            let mut layers = Vec::with_capacity(n);
            for _ in 0..n {
                layers.push(r.u32()?);
            }
            Ok(DiagramOp::SetShapeLayerMembers { page_id, shape_id, layers })
        }
        10 => Ok(DiagramOp::ReorderTopLevel {
            page_id: r.u32()?,
            shape_id: r.u32()?,
            to_index: r.len("to_index", MAX_SHAPES_PER_PAGE as u64)?,
        }),
        11 => Ok(DiagramOp::InsertConnect {
            page_id: r.u32()?,
            index: r.len("connect_idx", MAX_CONNECTS as u64)?,
            connect: read_connect(r)?,
        }),
        12 => Ok(DiagramOp::RemoveConnect {
            page_id: r.u32()?,
            index: r.len("connect_idx", MAX_CONNECTS as u64)?,
        }),
        13 => Ok(DiagramOp::AddPage {
            index: r.len("page_idx", MAX_PAGES as u64)?,
            page: Box::new(read_page(r)?),
        }),
        14 => Ok(DiagramOp::RemovePage { index: r.len("page_idx", MAX_PAGES as u64)? }),
        15 => Ok(DiagramOp::SetPageMeta {
            page_id: r.u32()?,
            name: r.str("page.name", MAX_NAME_BYTES as u64)?.into(),
            width_in: read_f64(r)?,
            height_in: read_f64(r)?,
            is_background: read_bool(r)?,
            back_page: read_opt_u32(r)?,
            auto_expand: read_bool(r)?,
            grid_spacing_in: read_f64(r)?,
            routing: read_page_routing(r)?,
        }),
        16 => Ok(DiagramOp::SetLayer { page_id: r.u32()?, layer: read_layer(r)? }),
        17 => Ok(DiagramOp::RemoveLayer { page_id: r.u32()?, layer_id: r.u32()? }),
        18 => Ok(DiagramOp::AddMaster {
            index: r.len("master_idx", MAX_MASTERS as u64)?,
            master: Box::new(read_master(r)?),
        }),
        19 => Ok(DiagramOp::RemoveMaster { index: r.len("master_idx", MAX_MASTERS as u64)? }),
        20 => Ok(DiagramOp::SetNextId { next_id: r.u32()? }),
        21 => Ok(DiagramOp::SetTheme { theme: read_theme(r)? }),
        22 => {
            let max_total = (MAX_PAGES as u64).saturating_mul(MAX_COMMENTS_PER_PAGE as u64);
            Ok(DiagramOp::AddComment {
                index: r.len("comment_idx", max_total)?,
                comment: read_comment_entry(r)?,
            })
        }
        23 => Ok(DiagramOp::EditComment {
            comment_id: r.u32()?,
            text: r.str("comment.text", MAX_COMMENT_BYTES as u64)?.into(),
        }),
        24 => Ok(DiagramOp::SetCommentResolved {
            comment_id: r.u32()?,
            resolved: read_bool(r)?,
        }),
        25 => Ok(DiagramOp::DeleteComment { comment_id: r.u32()? }),
        26 => Ok(DiagramOp::SetCommentAuthor {
            author: read_comment_author(r)?,
        }),
        27 => Ok(DiagramOp::RemoveCommentAuthor { author_id: r.u32()? }),
        28 => Ok(DiagramOp::SetGuide { page_id: r.u32()?, guide: read_guide(r)? }),
        29 => Ok(DiagramOp::RemoveGuide { page_id: r.u32()?, guide_id: r.u32()? }),
        30 => Ok(DiagramOp::SetMaster { master: Box::new(read_master(r)?) }),
        _ => Err(WireError::Invalid("diagram_op")),
    }
}
