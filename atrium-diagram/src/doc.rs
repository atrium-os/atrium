//! Open diagram state: `Diagram`, undo/redo `History`, transient `LivePreview`,
//! and crash-safe persona-overlay autosave (`base.<g>.odiagram` + `journal.<g>`).
//!
//! Strictly adheres to `AGENTS.md` persona storage rules: autosave journals and
//! custom stencils live only inside the persona's recovery/overlay directory
//! (never `/var/db` or `/tmp`). Zero `unsafe`, zero non-test `.unwrap()`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use officina_convert::crypt::CryptError;
use officina_convert::sealed::{self, Protection, Sealer};
use officina_convert::shape_data::{self, ShapeDataImportStats};
use officina_core::history::History;
use officina_core::journal::{self, JournalWriter};
use officina_core::wire::{Reader, Writer};
use officina_diagram::boolean::{boolean_shapes_ops, BoolOp, BooleanError};
use officina_diagram::comments::{
    add_comment_ops, delete_comment_ops, edit_comment_ops, toggle_comment_resolved_ops,
};
use officina_diagram::containers::{
    attach_color_by_value_ops, attach_data_bar_ops, attach_icon_set_ops, attach_text_callout_ops,
    clear_data_graphic_ops,
};
use officina_diagram::diff::{diff_diagrams, DiagramDiff};
use officina_diagram::dimension::{
    create_dimension_line_ops, sync_dimension_geometry, DimensionKind, DimensionUnit, CELL_DIM_KIND,
};
use officina_diagram::guides::{add_guide_ops, clear_guides_ops, remove_guide_ops};
use officina_diagram::hyperlinks::{clear_shape_hyperlink_ops, set_shape_hyperlink_ops};
use officina_diagram::journal::{decode_record, encode_record, JournalRecord};
use officina_diagram::layout::{
    align_shapes_ops, auto_layout_ops, distribute_shapes_ops, fit_page_to_content_ops,
    match_size_ops, AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutError,
    LayoutOptions, MatchSizeMode,
};
use officina_diagram::legend::{generate_bom_table_ops, generate_legend_ops};
use officina_diagram::masters::{create_master_from_selection_ops, update_master_style_ops};
use officina_diagram::mindmap::{
    add_mind_map_child_ops, add_mind_map_sibling_ops, create_mind_map_ops, CELL_MINDMAP_ROLE,
};
use officina_diagram::model::{
    Color, DataGraphicRule, Diagram, Fill, GuideAxis, Layer, LayerId, MasterId, Page, PageId,
    PropType, ShapeId, ShapeProperty, Stencil, Stroke, StructureKind, MAX_LAYERS, MAX_NAME_BYTES,
};
use officina_diagram::native;
use officina_diagram::ops::{DiagramOp, LivePreview};
use officina_diagram::path_edit::{fit_freehand_to_shape_ops, PathEditError};
use officina_diagram::richtext::{
    apply_rich_text_style_ops, set_shape_rich_text_ops, RichTextPatch,
};
use officina_diagram::routing;
use officina_diagram::shapesheet;
use officina_diagram::swimlanes::{
    add_org_subordinate_ops, add_swimlane_ops, create_cross_functional_flowchart_ops,
    SwimlaneOrientation,
};
use officina_diagram::table::{
    add_table_col_ops, add_table_row_ops, create_table_ops, set_table_cell_ops,
};
use officina_diagram::timeline::{
    add_timeline_milestone_ops, create_timeline_ops, find_timeline_bar_for_shape,
};
use officina_diagram::themes::{apply_theme_ops, ThemePreset};

/// One of the 4 live Visio Data Graphic rule types toggleable from the Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataGraphicKind {
    DataBar,
    IconSet,
    TextCallout,
    ColorByValue,
}

pub const UNDO_LIMIT: usize = 1_000;

const CURRENT: &str = "current";
const META: &str = "name";
const LOCK: &str = "lock";

fn base_path(dir: &Path, g: u64) -> PathBuf {
    dir.join(format!("base.{g}.odiagram"))
}

fn journal_path(dir: &Path, g: u64) -> PathBuf {
    dir.join(format!("journal.{g}"))
}

fn generation(dir: &Path) -> io::Result<u64> {
    fs::read_to_string(dir.join(CURRENT))?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad autosave generation"))
}

/// Acquires an exclusive non-blocking advisory lock on `dir/lock` using safe stdlib `File::try_lock`.
fn acquire_lock(dir: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(LOCK))?;
    f.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => {
            io::Error::new(io::ErrorKind::WouldBlock, "another window holds this autosave")
        }
        fs::TryLockError::Error(io_err) => io_err,
    })?;
    Ok(f)
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

fn commit_generation(dir: &Path, g: u64, old: Option<u64>) -> io::Result<()> {
    let cur_tmp = dir.join(".current.tmp");
    {
        let mut f = File::create(&cur_tmp)?;
        f.write_all(g.to_string().as_bytes())?;
        f.sync_all()?;
    }
    sync_dir(dir);
    fs::rename(&cur_tmp, dir.join(CURRENT))?;
    sync_dir(dir);
    if let Some(o) = old.filter(|&o| o != g) {
        let _ = fs::remove_file(base_path(dir, o));
        let _ = fs::remove_file(journal_path(dir, o));
    }
    Ok(())
}

/// Persona-overlay autosave directory (`base.<g>.odiagram` + `journal.<g>`).
pub struct Autosave {
    dir: PathBuf,
    journal: JournalWriter<File>,
    sealer: Option<Sealer>,
    unsynced: usize,
    _lock: File,
    g: u64,
}

impl Autosave {
    /// Initializes a new autosave generation for `diagram` in `dir`.
    pub fn start(
        dir: &Path,
        diagram: &Diagram,
        name: &str,
        sealer: Option<&Sealer>,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = acquire_lock(dir)?;
        let old = generation(dir).ok();
        let g = old.map_or(1, |v| v.saturating_add(1));

        let raw = native::write_diagram(diagram, None)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let base_bytes = match sealer {
            Some(s) => s.seal(&raw),
            None => raw,
        };
        let tmp = dir.join(".base.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&base_bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, base_path(dir, g))?;

        let j = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(journal_path(dir, g))?;
        j.sync_all()?;
        fs::write(dir.join(META), name.as_bytes())?;
        commit_generation(dir, g, old)?;

        Ok(Autosave {
            dir: dir.to_path_buf(),
            journal: JournalWriter::new(j),
            sealer: sealer.cloned(),
            unsynced: 0,
            _lock: lock,
            g,
        })
    }

    fn resume(dir: &Path, lock: File, g: u64, good_bytes: u64, sealer: Option<Sealer>) -> io::Result<Self> {
        let mut j = OpenOptions::new().write(true).open(journal_path(dir, g))?;
        j.set_len(good_bytes)?;
        j.seek(io::SeekFrom::End(0))?;
        j.sync_all()?;
        Ok(Autosave {
            dir: dir.to_path_buf(),
            journal: JournalWriter::new(j),
            sealer,
            unsynced: 0,
            _lock: lock,
            g,
        })
    }

    pub fn append(&mut self, rec: &JournalRecord) -> io::Result<()> {
        let mut w = Writer::new();
        encode_record(&mut w, rec);
        let payload = w.into_bytes();
        match &self.sealer {
            Some(s) => self.journal.append(&s.seal_small(&payload))?,
            None => self.journal.append(&payload)?,
        }
        self.unsynced = self.unsynced.saturating_add(1);
        Ok(())
    }

    pub fn sync(&mut self) -> io::Result<()> {
        if self.unsynced > 0 {
            self.journal.flush()?;
            self.journal.get_ref().sync_data()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    /// Rebases the autosave on a freshly saved `diagram` snapshot with an empty journal.
    pub fn rebase(&mut self, diagram: &Diagram, name: &str, sealer: Option<&Sealer>) -> io::Result<()> {
        let old = Some(self.g);
        let g = self.g.saturating_add(1);
        let raw = native::write_diagram(diagram, None)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let base_bytes = match sealer {
            Some(s) => s.seal(&raw),
            None => raw,
        };
        let tmp = self.dir.join(".base.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&base_bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, base_path(&self.dir, g))?;
        let j = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(journal_path(&self.dir, g))?;
        j.sync_all()?;
        fs::write(self.dir.join(META), name.as_bytes())?;
        commit_generation(&self.dir, g, old)?;
        self.journal = JournalWriter::new(j);
        self.sealer = sealer.cloned();
        self.unsynced = 0;
        self.g = g;
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn remove(self) -> io::Result<()> {
        let dir = self.dir.clone();
        drop(self);
        fs::remove_dir_all(&dir)
    }
}

/// Recovery summary returned by [`recover`] / [`recover_with`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovered {
    pub actions: usize,
    pub torn_bytes: usize,
}

/// Lists pending crash-recovery autosave directories under `root` not locked by any live process.
pub fn pending(root: &Path) -> Vec<(PathBuf, String)> {
    let Ok(rd) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<(PathBuf, String)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(CURRENT).is_file() && acquire_lock(p).is_ok())
        .map(|p| {
            let name = fs::read_to_string(p.join(META)).unwrap_or_else(|_| "Untitled Diagram".into());
            (p, name)
        })
        .collect();
    out.sort();
    out
}

/// Returns `true` if the autosave base in `dir` is password-sealed.
pub fn recovery_locked(dir: &Path) -> bool {
    let Ok(g) = generation(dir) else {
        return false;
    };
    let mut head = [0u8; 128];
    File::open(base_path(dir, g))
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && sealed::is_sealed(&head)
}

/// Recovers an unprotected autosave directory.
pub fn recover(dir: &Path) -> io::Result<(Doc, Recovered)> {
    recover_with(dir, None)
}

/// Recovers an autosave directory (with optional password if sealed).
pub fn recover_with(dir: &Path, password: Option<&str>) -> io::Result<(Doc, Recovered)> {
    let lock = acquire_lock(dir)?;
    let g = generation(dir)?;
    let raw_base = fs::read(base_path(dir, g))?;
    let mut protection = None;
    let plain_base = if sealed::is_sealed(&raw_base) {
        let Some(pw) = password else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "this diagram is protected with a password",
            ));
        };
        let (plain, sealer) = sealed::unseal(&raw_base, pw).map_err(|e| match e {
            CryptError::WrongPassword => {
                io::Error::new(io::ErrorKind::PermissionDenied, "that password doesn't open it")
            }
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        })?;
        protection = Some(Protection {
            password: pw.to_string(),
            sealer,
        });
        plain
    } else {
        raw_base
    };

    let mut diagram = native::read_diagram(&plain_base)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let name = fs::read_to_string(dir.join(META)).unwrap_or_else(|_| diagram.title.clone());

    let jbytes = fs::read(journal_path(dir, g)).unwrap_or_default();
    let parsed = journal::read(&jbytes);
    let mut history: History<DiagramOp> = History::new();
    let mut actions = 0usize;
    let mut dirty = false;
    let mut valid_records = 0usize;

    let mut undo_labels: Vec<String> = Vec::new();
    let mut redo_labels: Vec<String> = Vec::new();

    for raw_payload in &parsed.records {
        let payload = if let Some(ref p) = protection {
            let Some(unsealed) = p.sealer.open_small(raw_payload) else {
                break;
            };
            unsealed
        } else {
            (*raw_payload).to_vec()
        };
        let mut r = Reader::new(&payload);
        let Ok(rec) = decode_record(&mut r) else {
            break;
        };
        match rec {
            JournalRecord::Run { label, ops } => {
                history.run(&mut diagram, &label, ops);
                redo_labels.clear();
                undo_labels.push(label);
                if undo_labels.len() > UNDO_LIMIT {
                    let extra = undo_labels.len() - UNDO_LIMIT;
                    undo_labels.drain(..extra);
                }
                actions = actions.saturating_add(1);
                dirty = true;
            }
            JournalRecord::Undo => {
                if let Some(lbl) = history.undo(&mut diagram) {
                    let _ = undo_labels.pop();
                    redo_labels.push(lbl);
                    actions = actions.saturating_add(1);
                    dirty = true;
                }
            }
            JournalRecord::Redo => {
                if let Some(lbl) = history.redo(&mut diagram) {
                    let _ = redo_labels.pop();
                    undo_labels.push(lbl);
                    actions = actions.saturating_add(1);
                    dirty = true;
                }
            }
            JournalRecord::Saved => {
                dirty = false;
            }
        }
        valid_records = valid_records.saturating_add(1);
    }

    let sealer = protection.as_ref().map(|p| p.sealer.clone());
    let mut autosave = if valid_records < parsed.records.len() {
        // Corrupt mid-journal record: truncate cleanly by rebasing onto the recovered diagram.
        let mut a = Autosave::resume(dir, lock, g, 0, sealer.clone())?;
        a.rebase(&diagram, &name, sealer.as_ref())?;
        a
    } else {
        let good_bytes = jbytes.len().saturating_sub(parsed.torn_bytes) as u64;
        Autosave::resume(dir, lock, g, good_bytes, sealer)?
    };
    let _ = &mut autosave;

    let mut doc = Doc::from_diagram(name, diagram);
    doc.history = history;
    doc.undo_labels = undo_labels;
    doc.redo_labels = redo_labels;
    doc.dirty = dirty;
    doc.protection = protection;
    doc.autosave = Some(autosave);
    Ok((
        doc,
        Recovered {
            actions,
            torn_bytes: parsed.torn_bytes,
        },
    ))
}

/// Returns the persona-local directory for user-imported custom stencils
/// (never `/var/db` or `/tmp`). Returns `None` if no persona home/state dir exists.
pub fn custom_stencils_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ATRIUM_DIAGRAM_STENCILS_DIR") {
        return Some(PathBuf::from(p));
    }
    let recovery = Path::new("/atrium/recovery");
    if recovery.is_dir() {
        return Some(recovery.join("stencils"));
    }
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))?;
    Some(base.join("atrium-diagram/stencils"))
}

/// Saves a custom stencil into the persona's overlay stencil directory (if available).
pub fn save_custom_stencil(stencil: &Stencil) -> io::Result<Option<PathBuf>> {
    let Some(dir) = custom_stencils_dir() else {
        return Ok(None);
    };
    fs::create_dir_all(&dir)?;
    let safe_name: String = stencil
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let stem = if safe_name.is_empty() {
        "custom_stencil".to_string()
    } else {
        safe_name
    };
    let bytes = native::write_stencil(stencil)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let path = dir.join(format!("{stem}.ostencil"));
    let tmp = dir.join(format!(".{stem}.{}.tmp", std::process::id()));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &path)?;
    Ok(Some(path))
}

/// Loads all custom `.ostencil` libraries saved in the persona's stencil directory.
pub fn load_custom_stencils() -> Vec<Stencil> {
    let Some(dir) = custom_stencils_dir() else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ostencil"))
        .collect();
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        if let Ok(bytes) = fs::read(&p) {
            if let Ok(s) = native::read_stencil(&bytes) {
                out.push(s);
            }
        }
    }
    out
}

/// One open diagram document with undo history, autosave journal, and Import Notes.
pub struct Doc {
    pub name: String,
    pub diagram: Diagram,
    /// Snapshot of the diagram captured when opened/loaded for immediate baseline diffing.
    pub baseline: Diagram,
    pub page_idx: usize,
    pub history: History<DiagramOp>,
    undo_labels: Vec<String>,
    redo_labels: Vec<String>,
    pub dirty: bool,
    pub edits: u64,
    pub generation: u64,
    pub status: String,
    pub notes: Vec<String>,
    pub has_inert_macros: bool,
    pub protection: Option<Protection>,
    autosave: Option<Autosave>,
    preview: Option<LivePreview>,
}

impl Doc {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        let mut diagram = Diagram::new();
        diagram.title = name.clone();
        Self::from_diagram(name, diagram)
    }

    pub fn from_diagram(name: impl Into<String>, mut diagram: Diagram) -> Self {
        let name = name.into();
        if diagram.pages.is_empty() {
            let pid = diagram.alloc_id();
            diagram.pages.push(Page::new(pid, "Page-1"));
        }
        let has_inert_macros = diagram
            .opaque_parts
            .iter()
            .any(|p| p.path.to_ascii_lowercase().contains("vbaproject"));
        let baseline = diagram.clone();
        Doc {
            name,
            diagram,
            baseline,
            page_idx: 0,
            history: History::new(),
            undo_labels: Vec::new(),
            redo_labels: Vec::new(),
            dirty: false,
            edits: 0,
            generation: 1,
            status: String::new(),
            notes: Vec::new(),
            has_inert_macros,
            protection: None,
            autosave: None,
            preview: None,
        }
    }

    pub fn from_native(name: impl Into<String>, bytes: &[u8]) -> Result<Self, native::NativeError> {
        let diagram = native::read_diagram(bytes)?;
        Ok(Self::from_diagram(name, diagram))
    }

    pub fn current_page(&self) -> Option<&Page> {
        self.diagram.pages.get(self.page_idx)
    }

    pub fn current_page_mut(&mut self) -> Option<&mut Page> {
        self.diagram.pages.get_mut(self.page_idx)
    }

    pub fn current_page_id(&self) -> Option<PageId> {
        self.current_page().map(|p| p.id)
    }

    pub fn select_page(&mut self, idx: usize) {
        if idx < self.diagram.pages.len() {
            self.page_idx = idx;
            self.generation = self.generation.saturating_add(1);
        }
    }

    /// Applies an undoable transaction, recalculates ShapeSheet dependents, and journals it.
    pub fn run(&mut self, label: &str, ops: Vec<DiagramOp>) {
        if ops.is_empty() {
            return;
        }
        let rec = JournalRecord::Run {
            label: label.to_string(),
            ops: ops.clone(),
        };
        self.history.run(&mut self.diagram, label, ops);
        self.record_history_label(label);
        self.clamp_page_idx();
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.dirty = true;
        self.edits = self.edits.saturating_add(1);
        self.generation = self.generation.saturating_add(1);
        self.append_journal(&rec);
    }

    pub fn undo(&mut self) -> bool {
        self.cancel_preview();
        let Some(lbl) = self.history.undo(&mut self.diagram) else {
            return false;
        };
        let _ = self.undo_labels.pop();
        self.redo_labels.push(lbl);
        self.clamp_page_idx();
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.dirty = true;
        self.edits = self.edits.saturating_add(1);
        self.generation = self.generation.saturating_add(1);
        self.append_journal(&JournalRecord::Undo);
        true
    }

    pub fn redo(&mut self) -> bool {
        self.cancel_preview();
        let Some(lbl) = self.history.redo(&mut self.diagram) else {
            return false;
        };
        let _ = self.redo_labels.pop();
        self.undo_labels.push(lbl);
        self.clamp_page_idx();
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.dirty = true;
        self.edits = self.edits.saturating_add(1);
        self.generation = self.generation.saturating_add(1);
        self.append_journal(&JournalRecord::Redo);
        true
    }

    pub fn can_undo(&self) -> bool {
        self.history.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.history.can_redo()
    }

    /// Chronological list of undoable action labels (oldest first, latest last).
    pub fn undo_labels(&self) -> &[String] {
        &self.undo_labels
    }

    /// Chronological list of redoable action labels (next redo last).
    pub fn redo_labels(&self) -> &[String] {
        &self.redo_labels
    }

    fn record_history_label(&mut self, label: &str) {
        self.redo_labels.clear();
        self.undo_labels.push(label.to_string());
        if self.undo_labels.len() > UNDO_LIMIT {
            let extra = self.undo_labels.len() - UNDO_LIMIT;
            self.undo_labels.drain(..extra);
        }
    }

    /// Applies an undoable transaction AND bundles any rerouted incident 1D connectors
    /// into the SAME atomic transaction so Undo/Redo and the autosave journal stay exact.
    pub fn run_with_reroute(&mut self, label: &str, mut ops: Vec<DiagramOp>, moved: &[ShapeId]) {
        if ops.is_empty() {
            return;
        }
        if !moved.is_empty() {
            if let Some(page) = self.current_page().cloned() {
                let page_id = page.id;
                let mut sim = Diagram::new();
                sim.next_id = self.diagram.next_id;
                sim.pages = vec![page];
                for op in ops.clone() {
                    let _ = officina_core::history::Op::apply(op, &mut sim);
                }
                let before_reroute = sim.pages[0].shapes.clone();
                let rerouted = routing::reroute_affected(&mut sim.pages[0], moved);
                let mut dim_synced = false;
                for sh in &mut sim.pages[0].shapes {
                    if sh.cells.contains_key(CELL_DIM_KIND) {
                        sync_dimension_geometry(sh);
                        dim_synced = true;
                    }
                }
                if rerouted > 0 || dim_synced {
                    for sh in &sim.pages[0].shapes {
                        if !sh.is_1d {
                            continue;
                        }
                        let changed = before_reroute
                            .iter()
                            .find(|b| b.id == sh.id)
                            .is_none_or(|b| b != sh);
                        if changed {
                            ops.push(DiagramOp::SetShape {
                                page_id,
                                shape: Box::new(sh.clone()),
                            });
                        }
                    }
                }
            }
        }
        self.run(label, ops);
    }

    /// Runs automatic diagram layout on the active page as a single atomic undoable/journaled transaction.
    pub fn auto_layout(
        &mut self,
        algo: LayoutAlgorithm,
        opts: LayoutOptions,
    ) -> Result<bool, LayoutError> {
        let ops = auto_layout_ops(&self.diagram, self.page_idx, algo, opts)?;
        if ops.is_empty() {
            return Ok(false);
        }
        let label = match algo {
            LayoutAlgorithm::Hierarchical(LayoutDir::TopToBottom) => "Layout: Top-Down",
            LayoutAlgorithm::Hierarchical(LayoutDir::LeftToRight) => "Layout: Left-Right",
            LayoutAlgorithm::Hierarchical(LayoutDir::BottomToTop) => "Layout: Bottom-Up",
            LayoutAlgorithm::Hierarchical(LayoutDir::RightToLeft) => "Layout: Right-Left",
            LayoutAlgorithm::Tree(_) => "Layout: Org Tree",
            LayoutAlgorithm::Network => "Layout: Network",
        };
        self.run(label, ops);
        self.status = format!("Applied {label}.");
        Ok(true)
    }

    /// Aligns `ids` on the active page via `officina_diagram::layout::align_shapes_ops`
    /// as a single atomic undoable/journaled transaction (including connector reroute).
    pub fn align_shapes(&mut self, ids: &[ShapeId], mode: AlignMode) -> bool {
        let ops = align_shapes_ops(&self.diagram, self.page_idx, ids, mode);
        if ops.is_empty() {
            return false;
        }
        self.run("Align Shapes", ops);
        true
    }

    /// Distributes `ids` evenly on the active page via `officina_diagram::layout::distribute_shapes_ops`
    /// as a single atomic undoable/journaled transaction (including connector reroute).
    pub fn distribute_shapes(&mut self, ids: &[ShapeId], axis: DistributeAxis) -> bool {
        let ops = distribute_shapes_ops(&self.diagram, self.page_idx, ids, axis);
        if ops.is_empty() {
            return false;
        }
        self.run("Distribute Shapes", ops);
        true
    }

    /// Resizes `ids` to match the primary selected shape via `officina_diagram::layout::match_size_ops`
    /// as a single atomic undoable/journaled transaction.
    pub fn match_size(&mut self, ids: &[ShapeId], mode: MatchSizeMode) -> bool {
        let ops = match_size_ops(&self.diagram, self.page_idx, ids, mode);
        if ops.is_empty() {
            return false;
        }
        self.run("Match Size", ops);
        true
    }

    /// Shifts content and resizes the active page to fit all visible shapes with `margin_in`
    /// as a single atomic undoable/journaled transaction.
    pub fn fit_page_to_content(&mut self, margin_in: f64) -> bool {
        let ops = fit_page_to_content_ops(&self.diagram, self.page_idx, margin_in);
        if ops.is_empty() {
            return false;
        }
        self.run("Fit Page to Content", ops);
        self.status = "Fitted page to content.".into();
        true
    }

    /// Runs a 2D planar Boolean operation (`Union`, `Subtract`, `Intersect`, `Exclude`,
    /// or `Fragment`) on `shape_ids` on the active page as a single atomic undoable/journaled
    /// transaction, returning the newly inserted result shape ID(s).
    pub fn boolean_shapes(
        &mut self,
        shape_ids: &[ShapeId],
        op: BoolOp,
    ) -> Result<Vec<ShapeId>, BooleanError> {
        let ops = boolean_shapes_ops(&self.diagram, self.page_idx, shape_ids, op)?;
        let new_ids: Vec<ShapeId> = ops
            .iter()
            .filter_map(|o| match o {
                DiagramOp::InsertShape { shape, .. } => Some(shape.id),
                _ => None,
            })
            .collect();
        let label = match op {
            BoolOp::Union => "Boolean: Union",
            BoolOp::Subtract => "Boolean: Subtract",
            BoolOp::Intersect => "Boolean: Intersect",
            BoolOp::Exclude => "Boolean: Exclude",
            BoolOp::Fragment => "Boolean: Fragment",
        };
        self.run(label, ops);
        self.status = format!("Applied {label} ({} shape(s)).", new_ids.len());
        Ok(new_ids)
    }

    /// Fits a freehand pointer stroke (`pts_in` in page inches) into a smooth cubic Bézier
    /// vector shape as a single atomic undoable/journaled transaction.
    pub fn fit_freehand_shape(
        &mut self,
        pts_in: &[(f64, f64)],
        closed: bool,
        stroke: Stroke,
        fill: Fill,
    ) -> Result<ShapeId, PathEditError> {
        let (sid, ops) =
            fit_freehand_to_shape_ops(&self.diagram, self.page_idx, pts_in, closed, stroke, fill)?;
        self.run("Freehand Pen", ops);
        self.status = "Added freehand Bézier path.".into();
        Ok(sid)
    }

    /// Creates a live scaled 1D architectural dimension line between `p0_in` and `p1_in`
    /// as a single atomic undoable/journaled transaction.
    pub fn create_dimension_line(
        &mut self,
        p0_in: (f64, f64),
        p1_in: (f64, f64),
        offset_in: f64,
        kind: DimensionKind,
        unit: DimensionUnit,
    ) -> Result<ShapeId, String> {
        let (sid, ops) = create_dimension_line_ops(
            &self.diagram,
            self.page_idx,
            p0_in,
            p1_in,
            offset_in,
            kind,
            unit,
        )?;
        self.run("Dimension Line", ops);
        self.status = "Added architectural dimension line.".into();
        Ok(sid)
    }

    /// Adds a new layer to the active page via an undoable `DiagramOp::SetLayer`.
    pub fn add_layer(&mut self, name: impl Into<String>) -> Option<LayerId> {
        let page = self.current_page()?;
        if page.layers.len() >= MAX_LAYERS {
            return None;
        }
        let page_id = page.id;
        let next_lid = page.layers.iter().map(|l| l.id).max().map_or(0, |m| m + 1);
        let raw_name = name.into();
        let trimmed = raw_name.trim();
        let final_name = if trimmed.is_empty() {
            format!("Layer {}", page.layers.len() + 1)
        } else if trimmed.len() <= MAX_NAME_BYTES {
            trimmed.to_string()
        } else {
            let mut end = MAX_NAME_BYTES;
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            trimmed[..end].to_string()
        };
        let layer = Layer {
            id: next_lid,
            name: final_name,
            ..Default::default()
        };
        self.run("Add Layer", vec![DiagramOp::SetLayer { page_id, layer }]);
        Some(next_lid)
    }

    /// Renames layer `layer_id` on the active page via an undoable `DiagramOp::SetLayer`.
    pub fn rename_layer(&mut self, layer_id: LayerId, new_name: &str) -> bool {
        let trimmed = new_name.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_NAME_BYTES {
            return false;
        }
        let Some(page) = self.current_page() else {
            return false;
        };
        let page_id = page.id;
        let Some(mut layer) = page.layers.iter().find(|l| l.id == layer_id).cloned() else {
            return false;
        };
        if layer.name == trimmed {
            return false;
        }
        layer.name = trimmed.to_string();
        self.run("Rename Layer", vec![DiagramOp::SetLayer { page_id, layer }]);
        true
    }

    /// Deletes layer `layer_id` on the active page AND removes it from all shapes'
    /// `layer_members` in a single atomic undoable/journaled transaction.
    pub fn delete_layer(&mut self, layer_id: LayerId) -> bool {
        let Some(page) = self.current_page() else {
            return false;
        };
        if !page.layers.iter().any(|l| l.id == layer_id) {
            return false;
        }
        let page_id = page.id;
        let mut ops = Vec::new();
        for sh in &page.shapes {
            if sh.layer_members.contains(&layer_id) {
                let remaining: Vec<LayerId> = sh
                    .layer_members
                    .iter()
                    .copied()
                    .filter(|&id| id != layer_id)
                    .collect();
                ops.push(DiagramOp::SetShapeLayerMembers {
                    page_id,
                    shape_id: sh.id,
                    layers: remaining,
                });
            }
        }
        ops.push(DiagramOp::RemoveLayer { page_id, layer_id });
        self.run("Delete Layer", ops);
        true
    }

    /// Toggles / cycles a layer's 24-bit RGB color override (`None` -> Blue -> Red ->
    /// Green -> Amber -> Violet -> `None`) as an undoable/journaled transaction.
    pub fn toggle_layer_color_override(&mut self, layer_id: LayerId) -> bool {
        const PALETTE: &[u32] = &[0x2563EB, 0xDC2626, 0x16A34A, 0xD97706, 0x7C3AED];
        let Some(page) = self.current_page() else {
            return false;
        };
        let page_id = page.id;
        let Some(mut layer) = page.layers.iter().find(|l| l.id == layer_id).cloned() else {
            return false;
        };
        layer.color = match layer.color {
            None => Some(PALETTE[(layer_id as usize) % PALETTE.len()]),
            Some(cur) => match PALETTE.iter().position(|&c| c == cur) {
                Some(idx) if idx + 1 < PALETTE.len() => Some(PALETTE[idx + 1]),
                _ => None,
            },
        };
        self.run(
            "Toggle Layer Color",
            vec![DiagramOp::SetLayer { page_id, layer }],
        );
        true
    }

    /// Starts a transient `LivePreview` over `shape_ids`, incident glued connectors,
    /// enclosing `Container` shapes, and anchored `Callout` shapes so `Escape` and
    /// `Undo` restore every mutated shape cleanly.
    pub fn begin_preview(&mut self, shape_ids: &[ShapeId]) -> bool {
        self.cancel_preview();
        let Some(page_id) = self.current_page_id() else {
            return false;
        };
        let moved_set: std::collections::HashSet<ShapeId> = shape_ids.iter().copied().collect();
        let mut seen: std::collections::HashSet<ShapeId> = moved_set.clone();
        let mut all = Vec::with_capacity(shape_ids.len());
        for &id in shape_ids {
            all.push(id);
        }
        if let Some(page) = self.diagram.page(page_id) {
            for c in &page.connects {
                if moved_set.contains(&c.to_sheet) || moved_set.contains(&c.from_sheet) {
                    if seen.insert(c.from_sheet) {
                        all.push(c.from_sheet);
                    }
                }
            }
            for sh in &page.shapes {
                if sh.is_1d {
                    if seen.insert(sh.id) {
                        all.push(sh.id);
                    }
                    continue;
                }
                match sh.structure.kind {
                    officina_diagram::model::StructureKind::Container { .. }
                        if sh.structure.members.iter().any(|m| moved_set.contains(m)) =>
                    {
                        if seen.insert(sh.id) {
                            all.push(sh.id);
                        }
                    }
                    officina_diagram::model::StructureKind::Callout { target: Some(tid) }
                        if moved_set.contains(&tid) =>
                    {
                        if seen.insert(sh.id) {
                            all.push(sh.id);
                        }
                    }
                    _ => {}
                }
            }
        }
        self.preview = LivePreview::begin(&self.diagram, page_id, &all);
        self.preview.is_some()
    }

    pub fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    /// Live-reroutes connectors incident to `moved` during a drag preview and bumps generation.
    pub fn update_preview_reroute(&mut self, moved: &[ShapeId]) {
        if let Some(page) = self.diagram.pages.get_mut(self.page_idx) {
            let _ = routing::reroute_affected(page, moved);
            for sh in &mut page.shapes {
                if sh.cells.contains_key(CELL_DIM_KIND) {
                    sync_dimension_geometry(sh);
                }
            }
        }
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.generation = self.generation.saturating_add(1);
    }

    /// Applies a curated built-in [`ThemePreset`] across all pages (updating `doc.theme`,
    /// recalculating `THEMEVAL`/`THEMEGUARD` cells, and syncing theme-driven styles)
    /// as a single atomic undoable/journaled transaction.
    pub fn apply_theme(&mut self, preset: &ThemePreset) -> bool {
        let ops = apply_theme_ops(&self.diagram, preset);
        if ops.is_empty() {
            return false;
        }
        self.run(&format!("Theme: {}", preset.name), ops);
        self.status = format!("Applied theme “{}”.", preset.name);
        true
    }

    /// Runs `ops` placing a 2D shape (`placed_shape_id`) onto the active page and,
    /// if the shape lands squarely on an existing 1D connector, automatically splits
    /// that connector (`A -> B` -> `A -> placed_shape_id -> B`) inside the SAME
    /// atomic undoable/journaled transaction. Returns the newly cloned connector ID
    /// when a split occurred.
    pub fn run_with_split_insert(
        &mut self,
        label: &str,
        mut ops: Vec<DiagramOp>,
        placed_shape_id: ShapeId,
    ) -> Option<ShapeId> {
        if ops.is_empty() {
            return None;
        }
        let mut split_new_conn = None;
        if let Some(page) = self.current_page().cloned() {
            let mut sim = Diagram::new();
            sim.next_id = self.safe_next_id();
            sim.pages = vec![page];
            for op in ops.clone() {
                let _ = officina_core::history::Op::apply(op, &mut sim);
            }
            if let Some(conn_id) = routing::find_connector_at_shape(&sim.pages[0], placed_shape_id)
            {
                if let Ok((new_conn_id, split_ops)) =
                    routing::split_connector_with_shape_ops(&sim, 0, conn_id, placed_shape_id)
                {
                    ops.extend(split_ops);
                    split_new_conn = Some(new_conn_id);
                }
            }
        }
        self.run(label, ops);
        if split_new_conn.is_some() {
            self.status = "Split connector with inserted shape.".into();
        }
        split_new_conn
    }

    /// Attaches or toggles off one of the 4 live Data Graphics on `shape_id` (seeding
    /// a sensible default `ShapeProperty` if none matches yet) as a single atomic
    /// undoable/journaled transaction.
    pub fn toggle_data_graphic(&mut self, shape_id: ShapeId, kind: DataGraphicKind) -> bool {
        let Some(page) = self.current_page() else {
            return false;
        };
        let page_id = page.id;
        let Some(orig_shape) = page.shape(shape_id).cloned() else {
            return false;
        };
        let (_, _, _, _, locked, _) = page.effective_layer_state(&orig_shape.layer_members);
        if locked {
            return false;
        }

        // Toggle off if this Data Graphic rule kind is already attached.
        let already_has = orig_shape.data_graphic.as_ref().is_some_and(|dg| {
            dg.rules.iter().any(|r| match (kind, r) {
                (DataGraphicKind::DataBar, DataGraphicRule::DataBar { .. }) => true,
                (DataGraphicKind::IconSet, DataGraphicRule::IconSet { .. }) => true,
                (DataGraphicKind::TextCallout, DataGraphicRule::TextCallout { .. }) => true,
                (DataGraphicKind::ColorByValue, DataGraphicRule::ColorByValue { .. }) => true,
                _ => false,
            })
        });
        if already_has {
            let mut updated = orig_shape;
            if let Some(dg) = updated.data_graphic.as_mut() {
                dg.rules.retain(|r| !matches!(
                    (kind, r),
                    (DataGraphicKind::DataBar, DataGraphicRule::DataBar { .. })
                        | (DataGraphicKind::IconSet, DataGraphicRule::IconSet { .. })
                        | (DataGraphicKind::TextCallout, DataGraphicRule::TextCallout { .. })
                        | (DataGraphicKind::ColorByValue, DataGraphicRule::ColorByValue { .. })
                ));
                if dg.rules.is_empty() && dg.master_id.is_none() {
                    updated.data_graphic = None;
                }
            }
            self.run(
                "Toggle Data Graphic",
                vec![DiagramOp::SetShape {
                    page_id,
                    shape: Box::new(updated),
                }],
            );
            return true;
        }

        // Choose matching property or seed a sensible default property in the same atomic op.
        let mut seeded_shape = orig_shape;
        let (prop_name, prop_label, prop_val) = match kind {
            DataGraphicKind::DataBar => pick_or_seed_numeric_prop(
                &mut seeded_shape,
                "Progress",
                "Progress",
                "75%",
            ),
            DataGraphicKind::IconSet => pick_or_seed_numeric_prop(
                &mut seeded_shape,
                "Health",
                "Health",
                "90",
            ),
            DataGraphicKind::TextCallout => pick_or_seed_text_prop(
                &mut seeded_shape,
                "Status",
                "Status",
                "Active",
            ),
            DataGraphicKind::ColorByValue => pick_or_seed_text_prop(
                &mut seeded_shape,
                "Status",
                "Status",
                "Healthy",
            ),
        };

        let mut sim = Diagram::new();
        sim.pages = vec![page.clone()];
        if let Some(sh) = sim.pages[0].shape_mut(shape_id) {
            *sh = seeded_shape;
        }

        let res = match kind {
            DataGraphicKind::DataBar => attach_data_bar_ops(
                &sim,
                0,
                shape_id,
                prop_name,
                0.0,
                100.0,
                Color::rgb(0x25, 0x63, 0xEB),
            ),
            DataGraphicKind::IconSet => {
                attach_icon_set_ops(&sim, 0, shape_id, prop_name, vec![50.0, 80.0])
            }
            DataGraphicKind::TextCallout => {
                let bounded_label = truncate_utf8(&prop_label, MAX_NAME_BYTES);
                attach_text_callout_ops(&sim, 0, shape_id, prop_name, bounded_label)
            }
            DataGraphicKind::ColorByValue => {
                let mut rules = Vec::new();
                let trimmed = prop_val.trim();
                if !trimmed.is_empty()
                    && trimmed.len() <= MAX_NAME_BYTES
                    && !trimmed.eq_ignore_ascii_case("Healthy")
                    && !trimmed.eq_ignore_ascii_case("Active")
                    && !trimmed.eq_ignore_ascii_case("Warning")
                    && !trimmed.eq_ignore_ascii_case("Critical")
                {
                    rules.push((trimmed.to_string(), Color::rgb(0xDC, 0xFC, 0xE7)));
                }
                rules.extend([
                    ("Healthy".into(), Color::rgb(0xDC, 0xFC, 0xE7)),
                    ("Active".into(), Color::rgb(0xDB, 0xEA, 0xFE)),
                    ("Warning".into(), Color::rgb(0xFE, 0xF3, 0xC7)),
                    ("Critical".into(), Color::rgb(0xFE, 0xE2, 0xE2)),
                    (">=80".into(), Color::rgb(0xDC, 0xFC, 0xE7)),
                    ("50..80".into(), Color::rgb(0xFE, 0xF3, 0xC7)),
                    ("<50".into(), Color::rgb(0xFE, 0xE2, 0xE2)),
                ]);
                attach_color_by_value_ops(&sim, 0, shape_id, prop_name, rules)
            }
        };

        match res {
            Ok(ops) if !ops.is_empty() => {
                let label = match kind {
                    DataGraphicKind::DataBar => "Attach Data Bar",
                    DataGraphicKind::IconSet => "Attach Icon Set",
                    DataGraphicKind::TextCallout => "Attach Text Callout",
                    DataGraphicKind::ColorByValue => "Attach Color by Value",
                };
                self.run(label, ops);
                self.status = format!("{label}.");
                true
            }
            Ok(_) => false,
            Err(e) => {
                self.status = format!("Data Graphic error: {e}");
                false
            }
        }
    }

    /// Clears all Data Graphic rules on `shape_id` as a single atomic undoable/journaled transaction.
    pub fn clear_data_graphics(&mut self, shape_id: ShapeId) -> bool {
        let Some(page) = self.current_page() else {
            return false;
        };
        if let Some(sh) = page.shape(shape_id) {
            if page.effective_layer_state(&sh.layer_members).4 {
                return false;
            }
        }
        match clear_data_graphic_ops(&self.diagram, self.page_idx, shape_id) {
            Ok(ops) if !ops.is_empty() => {
                self.run("Clear Data Graphics", ops);
                self.status = "Cleared Data Graphics.".into();
                true
            }
            _ => false,
        }
    }

    /// Adds a review comment anchored to `shape_id` (or canvas coordinate `pos_in`)
    /// as a single atomic undoable/journaled transaction.
    pub fn add_comment(
        &mut self,
        shape_id: Option<ShapeId>,
        author: &str,
        text: &str,
        pos_in: (f64, f64),
    ) -> Result<u32, String> {
        let Some(page_id) = self.current_page_id() else {
            return Err("no active page".into());
        };
        let (cid, ops) = add_comment_ops(
            &self.diagram,
            page_id,
            shape_id,
            author,
            "",
            pos_in.0,
            pos_in.1,
            "2026-12-02",
            text,
        )?;
        self.run("Add Comment", ops);
        self.status = format!("Added review comment #{cid}.");
        Ok(cid)
    }

    /// Edits the body text of `comment_id` as a single atomic undoable/journaled transaction.
    pub fn edit_comment(&mut self, comment_id: u32, new_text: &str) -> Result<bool, String> {
        let ops = edit_comment_ops(&self.diagram, comment_id, new_text)?;
        self.run("Edit Comment", ops);
        self.status = format!("Updated review comment #{comment_id}.");
        Ok(true)
    }

    /// Toggles the `resolved` flag of `comment_id` as a single atomic undoable/journaled transaction.
    pub fn toggle_comment_resolved(&mut self, comment_id: u32) -> Result<bool, String> {
        let ops = toggle_comment_resolved_ops(&self.diagram, comment_id)?;
        self.run("Toggle Comment Resolved", ops);
        let is_res = self
            .diagram
            .comments
            .iter()
            .find(|c| c.id == comment_id)
            .is_some_and(|c| c.resolved);
        self.status = if is_res {
            format!("Resolved review comment #{comment_id}.")
        } else {
            format!("Reopened review comment #{comment_id}.")
        };
        Ok(true)
    }

    /// Deletes `comment_id` as a single atomic undoable/journaled transaction.
    pub fn delete_comment(&mut self, comment_id: u32) -> Result<bool, String> {
        let ops = delete_comment_ops(&self.diagram, comment_id)?;
        self.run("Delete Comment", ops);
        self.status = format!("Deleted review comment #{comment_id}.");
        Ok(true)
    }

    /// Sets or replaces the primary hyperlink on `shape_id` on the active page
    /// as a single atomic undoable/journaled transaction.
    pub fn set_shape_hyperlink(
        &mut self,
        shape_id: ShapeId,
        address: String,
        sub_address: String,
        description: String,
    ) -> Result<(), String> {
        let ops = set_shape_hyperlink_ops(
            &self.diagram,
            self.page_idx,
            shape_id,
            address,
            sub_address,
            description,
        )?;
        self.run("Set Hyperlink", ops);
        self.status = format!("Updated hyperlink on shape #{shape_id}.");
        Ok(())
    }

    /// Clears all hyperlinks from `shape_id` on the active page as a single atomic
    /// undoable/journaled transaction.
    pub fn clear_shape_hyperlink(&mut self, shape_id: ShapeId) -> Result<bool, String> {
        let ops = clear_shape_hyperlink_ops(&self.diagram, self.page_idx, shape_id)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Clear Hyperlink", ops);
        self.status = format!("Cleared hyperlink on shape #{shape_id}.");
        Ok(true)
    }

    /// Clamps every off-page shape across all pages inside page margins in one
    /// atomic undoable/journaled transaction. Returns the number of fix ops applied.
    pub fn auto_fix_out_of_bounds(&mut self) -> usize {
        let mut ops = Vec::new();
        for page_idx in 0..self.diagram.pages.len() {
            ops.extend(officina_diagram::validate::fix_out_of_bounds_ops(
                &self.diagram,
                page_idx,
            ));
        }
        let count = ops.len();
        if count > 0 {
            self.run("Auto-Fix Off-Page", ops);
            self.status = format!("Clamped off-page shapes inside page bounds ({count} updates).");
        } else {
            self.status = "No off-page shapes to auto-fix.".into();
        }
        count
    }

    /// Bulk-imports Shape Data from RFC 4180 CSV bytes (`--no-default-features`-safe)
    /// into matching shapes across foreground pages as a single atomic undoable transaction.
    pub fn import_shape_data_csv(&mut self, csv_bytes: &[u8]) -> Result<ShapeDataImportStats, String> {
        let mut draft = self.diagram.clone();
        let stats = shape_data::import_shape_data_csv(&mut draft, csv_bytes)?;

        let mut ops = Vec::new();
        for (pi, page) in draft.pages.iter().enumerate() {
            let Some(orig_page) = self.diagram.pages.get(pi) else {
                continue;
            };
            for shape in &page.shapes {
                if orig_page.shape(shape.id) != Some(shape) {
                    ops.push(DiagramOp::SetShape {
                        page_id: page.id,
                        shape: Box::new(shape.clone()),
                    });
                }
            }
        }
        if !ops.is_empty() {
            self.run("Import Shape Data (CSV)", ops);
        }
        self.status = format!(
            "Imported Shape Data CSV: {} shape(s) updated ({} updated, {} added, {} unmatched).",
            stats.shapes_matched,
            stats.properties_updated,
            stats.properties_inserted,
            stats.unmatched_rows
        );
        Ok(stats)
    }

    /// Inserts a 3-lane Cross-Functional Flowchart Swimlane Pool on the active page
    /// as a single atomic undoable/journaled transaction.
    pub fn insert_cross_functional_swimlane(
        &mut self,
        orientation: SwimlaneOrientation,
    ) -> Result<ShapeId, String> {
        let (pool_id, ops) = create_cross_functional_flowchart_ops(
            &self.diagram,
            self.page_idx,
            "Cross-Functional Process",
            &["Lane 1", "Lane 2", "Lane 3"],
            &["Phase 1", "Phase 2"],
            orientation,
        )?;
        self.run("Insert Cross-Functional Swimlane", ops);
        self.status = match orientation {
            SwimlaneOrientation::Horizontal => "Inserted Horizontal Cross-Functional Swimlane.".into(),
            SwimlaneOrientation::Vertical => "Inserted Vertical Cross-Functional Swimlane.".into(),
        };
        Ok(pool_id)
    }

    /// Appends a new swimlane band to `pool_id` (or the selected/first Swimlane pool on
    /// the current page) and auto-resizes the pool cleanly in one undoable transaction.
    pub fn add_swimlane_to_pool(
        &mut self,
        selected_id: Option<ShapeId>,
        lane_title: Option<&str>,
    ) -> Result<ShapeId, String> {
        let page = self
            .current_page()
            .ok_or_else(|| "no active page".to_string())?;
        let pool_id = selected_id
            .and_then(|sid| {
                // If `sid` is itself a pool (Swimlane with members or not owned by another Swimlane), use it;
                // if `sid` is a child lane inside a pool, resolve its parent pool.
                if let Some(parent_pool) = page.shapes.iter().find(|p| {
                    matches!(p.structure.kind, StructureKind::Swimlane { .. })
                        && p.structure.members.contains(&sid)
                }) {
                    return Some(parent_pool.id);
                }
                page.shape(sid)
                    .filter(|s| matches!(s.structure.kind, StructureKind::Swimlane { .. }))
                    .map(|s| s.id)
            })
            .or_else(|| {
                page.shapes
                    .iter()
                    .find(|s| {
                        matches!(s.structure.kind, StructureKind::Swimlane { .. })
                            && !s.structure.members.is_empty()
                    })
                    .or_else(|| {
                        page.shapes
                            .iter()
                            .find(|s| matches!(s.structure.kind, StructureKind::Swimlane { .. }))
                    })
                    .map(|s| s.id)
            })
            .ok_or_else(|| "no Swimlane pool on current page".to_string())?;

        let next_num = page
            .shape(pool_id)
            .map_or(1, |p| p.structure.members.len().saturating_add(1));
        let default_title = format!("Lane {next_num}");
        let title = lane_title.unwrap_or(&default_title);
        let (lane_id, ops) = add_swimlane_ops(&self.diagram, self.page_idx, pool_id, title)?;
        self.run("Add Swimlane", ops);
        self.status = format!("Added swimlane “{title}”.");
        Ok(lane_id)
    }

    /// Adds a styled Org Chart subordinate under `manager_id` with a glued orthogonal
    /// connector and compact `Tree(TopToBottom)` layout in one undoable transaction.
    pub fn add_org_subordinate(
        &mut self,
        manager_id: ShapeId,
        name: Option<&str>,
        role: Option<&str>,
    ) -> Result<ShapeId, String> {
        let count = self
            .current_page()
            .map_or(1, |p| p.shapes.iter().filter(|s| !s.is_1d).count().saturating_add(1));
        let default_name = format!("Team Member {count}");
        let n = name.unwrap_or(&default_name);
        let r = role.unwrap_or("Engineer");
        let (sub_id, ops) =
            add_org_subordinate_ops(&self.diagram, self.page_idx, manager_id, n, r)?;
        self.run("Add Org Subordinate", ops);
        self.status = format!("Added subordinate “{n}”.");
        Ok(sub_id)
    }

    /// Adds a persistent ruler guide on the current page at `pos_in` (Y-up inches) in one undoable transaction.
    pub fn add_guide(&mut self, axis: GuideAxis, pos_in: f64) -> Result<u32, String> {
        let Some(page_id) = self.current_page_id() else {
            return Err("no active page".into());
        };
        let (gid, ops) = add_guide_ops(&self.diagram, page_id, axis, pos_in)?;
        self.run("Add Guide", ops);
        let dir = match axis {
            GuideAxis::Horizontal => "horizontal",
            GuideAxis::Vertical => "vertical",
        };
        self.status = format!("Added {dir} guide at {pos_in:.2} in.");
        Ok(gid)
    }

    /// Adds a persistent horizontal or vertical guide near the center of the active page,
    /// staggering by `0.5 in` if a guide already sits at that position.
    pub fn add_default_guide(&mut self, axis: GuideAxis) -> Result<u32, String> {
        let Some(page) = self.current_page() else {
            return Err("no active page".into());
        };
        let extent = match axis {
            GuideAxis::Horizontal => page.height_in.max(1.0),
            GuideAxis::Vertical => page.width_in.max(1.0),
        };
        let mut pos = (extent * 0.5 * 4.0).round() / 4.0;
        let mut step = 0usize;
        while step < 16
            && page
                .guides
                .iter()
                .any(|g| g.axis == axis && (g.pos_in - pos).abs() < 0.05)
        {
            step += 1;
            let sign = if step % 2 == 1 { 1.0 } else { -1.0 };
            let mag = ((step + 1) / 2) as f64 * 0.5;
            pos = (extent * 0.5 + sign * mag).clamp(0.25, (extent - 0.25).max(0.25));
        }
        self.add_guide(axis, pos)
    }

    /// Removes persistent guide `guide_id` from the current page atomically.
    pub fn remove_guide(&mut self, guide_id: u32) -> Result<(), String> {
        let Some(page_id) = self.current_page_id() else {
            return Err("no active page".into());
        };
        let ops = remove_guide_ops(&self.diagram, page_id, guide_id)?;
        self.run("Remove Guide", ops);
        self.status = "Removed page guide.".into();
        Ok(())
    }

    /// Clears all persistent guides on the current page in one undoable transaction.
    pub fn clear_guides(&mut self) -> usize {
        let Some(page_id) = self.current_page_id() else {
            return 0;
        };
        let Ok(ops) = clear_guides_ops(&self.diagram, page_id) else {
            return 0;
        };
        let count = ops.len();
        if count > 0 {
            self.run("Clear Page Guides", ops);
            self.status = format!("Cleared {count} page guide(s).");
        } else {
            self.status = "No guides on this page.".into();
        }
        count
    }

    /// Saves the selected shape(s) on the current page as a reusable custom [`Master`]
    /// normalized to local `[0, w] x [0, h]` in one undoable transaction.
    pub fn save_selection_as_master(
        &mut self,
        shape_ids: &[ShapeId],
        name: Option<&str>,
    ) -> Result<MasterId, String> {
        let fallback_name = if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
            truncate_utf8(n, MAX_NAME_BYTES)
        } else if shape_ids.len() == 1 {
            let from_shape = self
                .current_page()
                .and_then(|p| p.shape(shape_ids[0]))
                .map(|s| {
                    let txt = s.text.plain_string();
                    let t = txt.trim();
                    if !t.is_empty() {
                        t.lines().next().unwrap_or(t).trim().to_string()
                    } else if !s.name.trim().is_empty() {
                        s.name.trim().to_string()
                    } else {
                        String::new()
                    }
                })
                .filter(|s| !s.is_empty());
            truncate_utf8(
                &from_shape.unwrap_or_else(|| format!("Custom Master {}", self.diagram.masters.len() + 1)),
                MAX_NAME_BYTES,
            )
        } else {
            format!("Custom Master {}", self.diagram.masters.len() + 1)
        };
        let (mid, ops) = create_master_from_selection_ops(
            &self.diagram,
            self.page_idx,
            shape_ids,
            &fallback_name,
        )?;
        self.run("Save Selection as Master", ops);
        self.status = format!("Saved custom master “{fallback_name}”.");
        Ok(mid)
    }

    /// Updates `master_id`'s default fill/line/text colours and propagates changes to all
    /// non-overridden instances across every page in one undoable transaction.
    pub fn propagate_master_style(
        &mut self,
        master_id: MasterId,
        fill: Option<Color>,
        line_color: Option<Color>,
        text_color: Option<Color>,
    ) -> Result<usize, String> {
        let ops = update_master_style_ops(&self.diagram, master_id, fill, line_color, text_color)?;
        let count = ops.len();
        if count > 0 {
            self.run("Update Master Style", ops);
            self.status = format!(
                "Updated master style ({} item(s) synced across pages).",
                count
            );
        }
        Ok(count)
    }

    /// Reads the current fill, stroke, and text colours from `shape_id` and propagates them
    /// back to its linked `Master` and all non-overridden instances across all pages.
    pub fn propagate_selected_master_style(&mut self, shape_id: ShapeId) -> Result<usize, String> {
        let (master_id, fill, line_color, text_color) = {
            let Some(page) = self.current_page() else {
                return Err("no active page".into());
            };
            let Some(sh) = page.shape(shape_id) else {
                return Err("selected shape not found".into());
            };
            let Some(mid) = sh.master_id else {
                return Err("selected shape is not linked to a master".into());
            };
            let resolved = shapesheet::resolve_style(&self.diagram, sh, None);
            let fill = match resolved.fill {
                Fill::Solid(c) => Some(c),
                _ => None,
            };
            let line_color = resolved.stroke.color;
            let text_color = sh.text.char_styles.first().map(|c| c.color);
            (mid, fill, line_color, text_color)
        };
        self.propagate_master_style(master_id, fill, line_color, text_color)
    }

    /// Commits the active `LivePreview` as ONE undoable transaction and journals it.
    pub fn commit_preview(&mut self, label: &str) -> bool {
        self.commit_preview_with_split_insert(label, None)
    }

    /// Commits the active `LivePreview` and, if a single dropped 2D shape (`dropped_id`)
    /// landed squarely on an existing 1D connector, automatically splits that connector
    /// inside the SAME atomic undoable/journaled transaction so a single Undo restores
    /// both the pre-drag position and the original unsplit connector.
    pub fn commit_preview_with_split_insert(
        &mut self,
        label: &str,
        dropped_id: Option<ShapeId>,
    ) -> bool {
        let Some(prev) = self.preview.take() else {
            return false;
        };
        if let Some(sid) = dropped_id {
            let mut tmp_hist: History<DiagramOp> = History::new();
            let fwd = prev.commit(&mut self.diagram, &mut tmp_hist, label);
            if fwd.is_empty() {
                return false;
            }
            let post_xform = self
                .current_page()
                .and_then(|p| p.shape(sid))
                .map(|s| s.xform);
            // Rewind to the exact pre-drag state so split detection tests the original
            // un-detoured connector geometry and single Undo restores pre-drag state cleanly.
            let _ = tmp_hist.undo(&mut self.diagram);
            if let (Some(xf), Some(pre_page)) = (post_xform, self.current_page().cloned()) {
                let mut sim = Diagram::new();
                sim.next_id = self.safe_next_id();
                sim.pages = vec![pre_page];
                if let Some(sh) = sim.pages[0].shape_mut(sid) {
                    sh.xform = xf;
                }
                if let Some(conn_id) = routing::find_connector_at_shape(&sim.pages[0], sid) {
                    if let Ok((_, split_ops)) =
                        routing::split_connector_with_shape_ops(&sim, 0, conn_id, sid)
                    {
                        let mut combined: Vec<DiagramOp> = fwd
                            .into_iter()
                            .filter(|op| !op_targets_shape(op, conn_id))
                            .collect();
                        combined.extend(split_ops);
                        self.run(label, combined);
                        self.status = "Split connector with dropped shape.".into();
                        return true;
                    }
                }
            }
            self.run(label, fwd);
            return true;
        }
        let fwd = prev.commit(&mut self.diagram, &mut self.history, label);
        if fwd.is_empty() {
            return false;
        }
        self.record_history_label(label);
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.dirty = true;
        self.edits = self.edits.saturating_add(1);
        self.generation = self.generation.saturating_add(1);
        self.append_journal(&JournalRecord::Run {
            label: label.to_string(),
            ops: fwd,
        });
        true
    }

    /// Cancels the active `LivePreview`, restoring pre-drag state without touching redo.
    pub fn cancel_preview(&mut self) -> bool {
        let Some(prev) = self.preview.take() else {
            return false;
        };
        prev.cancel(&mut self.diagram);
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.generation = self.generation.saturating_add(1);
        true
    }

    pub fn autosave_to(&mut self, dir: &Path) -> io::Result<()> {
        let sealer = self.protection.as_ref().map(|p| &p.sealer);
        let a = Autosave::start(dir, &self.diagram, &self.name, sealer)?;
        self.autosave = Some(a);
        Ok(())
    }

    pub fn autosave(&mut self) -> Option<&mut Autosave> {
        self.autosave.as_mut()
    }

    pub fn saved(&mut self) -> io::Result<()> {
        self.dirty = false;
        if let Some(a) = self.autosave.as_mut() {
            let sealer = self.protection.as_ref().map(|p| &p.sealer);
            a.rebase(&self.diagram, &self.name, sealer)?;
        }
        Ok(())
    }

    pub fn set_password(&mut self, password: Option<&str>) -> io::Result<()> {
        self.protection = password.map(Protection::new);
        self.dirty = true;
        if let Some(a) = self.autosave.as_mut() {
            let sealer = self.protection.as_ref().map(|p| &p.sealer);
            a.rebase(&self.diagram, &self.name, sealer)?;
        }
        Ok(())
    }

    /// Serializes the current diagram to native `.odiagram` bytes (sealing if password-protected).
    pub fn stored_native(&self) -> io::Result<Vec<u8>> {
        let raw = native::write_diagram(&self.diagram, None)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        match &self.protection {
            Some(p) => Ok(p.sealer.seal(&raw)),
            None => Ok(raw),
        }
    }

    /// Auto-generates and inserts a grouped Visio Legend Card on the active page as a
    /// single atomic undoable transaction.
    pub fn insert_legend(&mut self, title: Option<&str>) -> Result<ShapeId, String> {
        let title_str = title.unwrap_or("Legend");
        let ops = generate_legend_ops(&self.diagram, self.page_idx, title_str)?;
        let group_id = ops
            .iter()
            .find_map(|op| match op {
                DiagramOp::InsertShape {
                    shape,
                    parent: None,
                    ..
                } => Some(shape.id),
                _ => None,
            })
            .ok_or_else(|| "legend generator produced no group shape".to_string())?;
        self.run("Insert Legend", ops);
        self.status = "Inserted Legend card.".into();
        Ok(group_id)
    }

    /// Auto-generates and inserts a native vector Bill-of-Materials (BOM) Summary Table
    /// on the active page as a single atomic undoable transaction.
    pub fn insert_bom_table(&mut self, title: Option<&str>) -> Result<ShapeId, String> {
        let title_str = title.unwrap_or("Bill of Materials");
        let ops = generate_bom_table_ops(&self.diagram, self.page_idx, title_str)?;
        let group_id = ops
            .iter()
            .find_map(|op| match op {
                DiagramOp::InsertShape {
                    shape,
                    parent: None,
                    ..
                } => Some(shape.id),
                _ => None,
            })
            .ok_or_else(|| "BOM generator produced no group shape".to_string())?;
        self.run("Insert BOM Table", ops);
        self.status = "Inserted BOM summary table.".into();
        Ok(group_id)
    }

    /// Inserts a balanced radial Mind Map (central pill topic + 4 color-coded branches
    /// with smooth curved Bézier connectors) as a single atomic undoable transaction.
    pub fn insert_mind_map(&mut self, root_title: Option<&str>) -> Result<ShapeId, String> {
        let title = root_title.unwrap_or("Central Topic");
        let ops = create_mind_map_ops(&self.diagram, self.page_idx, title)?;
        let root_id = ops
            .iter()
            .find_map(|op| match op {
                DiagramOp::InsertShape { shape, .. }
                    if shape
                        .cells
                        .get(CELL_MINDMAP_ROLE)
                        .and_then(|c| c.val.as_str())
                        == Some("root") =>
                {
                    Some(shape.id)
                }
                _ => None,
            })
            .ok_or_else(|| "mind map generator produced no root shape".to_string())?;
        self.run("Insert Mind Map", ops);
        self.status = "Inserted Mind Map.".into();
        Ok(root_id)
    }

    /// Adds a child topic under Mind Map node `parent_id` and rebalances siblings
    /// in a single atomic undoable transaction.
    pub fn add_mind_map_child(
        &mut self,
        parent_id: ShapeId,
        label: Option<&str>,
    ) -> Result<ShapeId, String> {
        let lbl = label.unwrap_or("Subtopic");
        let (child_id, ops) = add_mind_map_child_ops(&self.diagram, self.page_idx, parent_id, lbl)?;
        self.run("Add Mind Map Child", ops);
        self.status = "Added Mind Map child topic.".into();
        Ok(child_id)
    }

    /// Adds a sibling topic alongside Mind Map node `node_id` (falling back to child
    /// on the root node) and rebalances in a single atomic undoable transaction.
    pub fn add_mind_map_sibling(
        &mut self,
        node_id: ShapeId,
        label: Option<&str>,
    ) -> Result<ShapeId, String> {
        let lbl = label.unwrap_or("Sibling Topic");
        let (sib_id, ops) = add_mind_map_sibling_ops(&self.diagram, self.page_idx, node_id, lbl)?;
        self.run("Add Mind Map Sibling", ops);
        self.status = "Added Mind Map sibling topic.".into();
        Ok(sib_id)
    }

    /// Inserts a horizontal Project Timeline bar with evenly spaced diamond milestones,
    /// vertical stems, and alternating above/below callout cards in one atomic transaction.
    pub fn insert_timeline(
        &mut self,
        title: Option<&str>,
        milestones: Option<&[(&str, &str)]>,
    ) -> Result<ShapeId, String> {
        let default_milestones: [(&str, &str); 4] = [
            ("Q1", "Kickoff"),
            ("Q2", "Alpha"),
            ("Q3", "Beta"),
            ("Q4", "Launch"),
        ];
        let bar_title = title.unwrap_or("Project Timeline");
        let items = milestones.unwrap_or(&default_milestones);
        let (bar_id, ops) = create_timeline_ops(&self.diagram, self.page_idx, bar_title, items)?;
        self.run("Insert Project Timeline", ops);
        self.status = "Inserted Project Timeline.".into();
        Ok(bar_id)
    }

    /// Appends a new milestone to the Timeline owning `shape_id` and evenly redistributes
    /// all milestones along the bar in one atomic undoable transaction.
    pub fn add_timeline_milestone(
        &mut self,
        shape_id: ShapeId,
        date_label: Option<&str>,
        title: Option<&str>,
    ) -> Result<ShapeId, String> {
        let page = self
            .diagram
            .pages
            .get(self.page_idx)
            .ok_or_else(|| "active page not found".to_string())?;
        let bar_id = find_timeline_bar_for_shape(page, shape_id)
            .ok_or_else(|| "selected shape is not part of a timeline".to_string())?;
        let existing_count = page
            .shapes
            .iter()
            .filter(|s| find_timeline_bar_for_shape(page, s.id) == Some(bar_id))
            .filter(|s| {
                s.cells
                    .get(officina_diagram::timeline::CELL_TIMELINE_ROLE)
                    .and_then(|c| c.val.as_str())
                    == Some("milestone")
            })
            .count();
        let next_idx = existing_count.saturating_add(1);
        let default_date = format!("M{next_idx}");
        let default_title = format!("Milestone {next_idx}");
        let date = date_label.unwrap_or(&default_date);
        let mtitle = title.unwrap_or(&default_title);
        let (mid, ops) =
            add_timeline_milestone_ops(&self.diagram, self.page_idx, bar_id, date, mtitle)?;
        self.run("Add Timeline Milestone", ops);
        self.status = "Added Timeline milestone.".into();
        Ok(mid)
    }

    /// Applies a [`RichTextPatch`] (bold, italic, underline, color, font size / delta,
    /// bullet toggle, alignment) onto `shape_id` in one atomic undoable transaction.
    pub fn apply_rich_text_style(
        &mut self,
        shape_id: ShapeId,
        patch: &RichTextPatch,
    ) -> Result<bool, String> {
        let ops = apply_rich_text_style_ops(&self.diagram, self.page_idx, shape_id, patch)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Format Rich Text", ops);
        self.status = "Updated text formatting.".into();
        Ok(true)
    }

    /// Parses lightweight inline rich-text markup (`**bold**`, `*italic*`, `` `mono` ``,
    /// `- bullets`) onto `shape_id` in one atomic undoable transaction.
    pub fn set_shape_rich_text(
        &mut self,
        shape_id: ShapeId,
        markup: &str,
    ) -> Result<bool, String> {
        let ops = set_shape_rich_text_ops(&self.diagram, self.page_idx, shape_id, markup)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Set Rich Text", ops);
        self.status = "Updated shape text.".into();
        Ok(true)
    }

    /// Inserts a native vector Table group on the active page in one atomic undoable transaction.
    pub fn insert_table(
        &mut self,
        rows: usize,
        cols: usize,
        headers: &[&str],
    ) -> Result<ShapeId, String> {
        let (table_id, ops) = create_table_ops(&self.diagram, self.page_idx, rows, cols, headers)?;
        self.run("Insert Table", ops);
        self.status = format!("Inserted {rows}x{cols} table.");
        Ok(table_id)
    }

    /// Updates a single table cell `(row, col)` (supporting inline rich-text markup)
    /// in one atomic undoable transaction.
    pub fn set_table_cell(
        &mut self,
        table_id: ShapeId,
        row: usize,
        col: usize,
        text: &str,
    ) -> Result<bool, String> {
        let ops = set_table_cell_ops(&self.diagram, self.page_idx, table_id, row, col, text)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Edit Table Cell", ops);
        self.status = format!("Updated table cell R{}C{}.", row + 1, col + 1);
        Ok(true)
    }

    /// Appends one row to `table_id`, resizing the table and cells inside page bounds.
    pub fn add_table_row(&mut self, table_id: ShapeId) -> Result<bool, String> {
        let ops = add_table_row_ops(&self.diagram, self.page_idx, table_id)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Add Table Row", ops);
        self.status = "Added table row.".into();
        Ok(true)
    }

    /// Appends one column to `table_id`, resizing the table and cells inside page bounds.
    pub fn add_table_col(&mut self, table_id: ShapeId) -> Result<bool, String> {
        let ops = add_table_col_ops(&self.diagram, self.page_idx, table_id)?;
        if ops.is_empty() {
            return Ok(false);
        }
        self.run("Add Table Column", ops);
        self.status = "Added table column.".into();
        Ok(true)
    }

    /// Computes a structural & visual diff from this document's open-time `baseline` to
    /// its current `diagram`.
    pub fn diff_against_baseline(&self) -> DiagramDiff {
        diff_diagrams(&self.baseline, &self.diagram)
    }

    /// Computes a structural & visual diff from an external `base` diagram to this
    /// document's current `diagram`.
    pub fn diff_against(&self, base: &Diagram) -> DiagramDiff {
        diff_diagrams(base, &self.diagram)
    }

    pub fn close(mut self) -> io::Result<()> {
        if let Some(a) = self.autosave.take() {
            a.remove()?;
        }
        Ok(())
    }

    fn safe_next_id(&self) -> ShapeId {
        let mut max_id = self.diagram.next_id;
        for p in &self.diagram.pages {
            max_id = max_id.max(p.id.saturating_add(1));
            for s in &p.shapes {
                max_id = max_id.max(s.id.saturating_add(1));
            }
        }
        max_id
    }

    fn clamp_page_idx(&mut self) {
        if self.diagram.pages.is_empty() {
            let pid = self.diagram.alloc_id();
            self.diagram.pages.push(Page::new(pid, "Page-1"));
        }
        if self.page_idx >= self.diagram.pages.len() {
            self.page_idx = self.diagram.pages.len().saturating_sub(1);
        }
    }

    fn append_journal(&mut self, rec: &JournalRecord) {
        if let Some(a) = self.autosave.as_mut() {
            if let Err(e) = a.append(rec) {
                self.status = format!("Autosave warning: {e}");
            }
        }
    }
}

fn op_targets_shape(op: &DiagramOp, shape_id: ShapeId) -> bool {
    match op {
        DiagramOp::SetShape { shape, .. } => shape.id == shape_id,
        DiagramOp::SetShapeXform { shape_id: sid, .. }
        | DiagramOp::SetShapeLine1D { shape_id: sid, .. } => *sid == shape_id,
        _ => false,
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn unique_prop_name(
    properties: &[ShapeProperty],
    base: &str,
) -> String {
    if !properties.iter().any(|p| p.name.eq_ignore_ascii_case(base)) {
        return base.to_string();
    }
    for n in 2..=64u32 {
        let cand = format!("{base}{n}");
        if !properties.iter().any(|p| p.name.eq_ignore_ascii_case(&cand)) {
            return cand;
        }
    }
    format!("{base}_dg")
}

fn prop_is_numeric(raw: &str) -> bool {
    let cleaned = raw
        .trim()
        .trim_start_matches(['$', '€', '£'])
        .trim_end_matches('%')
        .replace(',', "");
    cleaned.parse::<f64>().ok().is_some_and(|v| v.is_finite())
}

fn pick_or_seed_numeric_prop(
    shape: &mut officina_diagram::model::Shape,
    default_name: &str,
    default_label: &str,
    default_val: &str,
) -> (String, String, String) {
    if let Some(p) = shape.properties.iter().find(|p| {
        let name = p.name.trim();
        !name.is_empty() && name.len() <= MAX_NAME_BYTES && prop_is_numeric(&p.value)
    }) {
        let lbl = if p.label.trim().is_empty() {
            p.name.clone()
        } else {
            p.label.clone()
        };
        return (p.name.clone(), lbl, p.value.clone());
    }
    // Reuse an existing empty property with the same name instead of appending a duplicate.
    if let Some(p) = shape
        .properties
        .iter_mut()
        .find(|p| p.name.eq_ignore_ascii_case(default_name) && p.value.trim().is_empty())
    {
        p.value = default_val.into();
        if p.label.trim().is_empty() {
            p.label = default_label.into();
        }
        p.prop_type = PropType::Number;
        return (p.name.clone(), p.label.clone(), p.value.clone());
    }
    // Avoid shadowing an existing non-numeric property with the same name.
    let name = unique_prop_name(&shape.properties, default_name);
    let label = if name == default_name {
        default_label.to_string()
    } else {
        name.clone()
    };
    shape.properties.push(ShapeProperty {
        name: name.clone(),
        label: label.clone(),
        prop_type: PropType::Number,
        value: default_val.into(),
        ..Default::default()
    });
    (name, label, default_val.into())
}

fn pick_or_seed_text_prop(
    shape: &mut officina_diagram::model::Shape,
    default_name: &str,
    default_label: &str,
    default_val: &str,
) -> (String, String, String) {
    if let Some(p) = shape.properties.iter().find(|p| {
        let name = p.name.trim();
        !name.is_empty() && name.len() <= MAX_NAME_BYTES && !p.value.trim().is_empty()
    }) {
        let lbl = if p.label.trim().is_empty() {
            p.name.clone()
        } else {
            p.label.clone()
        };
        return (p.name.clone(), lbl, p.value.clone());
    }
    // Reuse an existing empty property with the same name instead of appending a duplicate.
    if let Some(p) = shape
        .properties
        .iter_mut()
        .find(|p| p.name.eq_ignore_ascii_case(default_name) && p.value.trim().is_empty())
    {
        p.value = default_val.into();
        if p.label.trim().is_empty() {
            p.label = default_label.into();
        }
        return (p.name.clone(), p.label.clone(), p.value.clone());
    }
    let name = unique_prop_name(&shape.properties, default_name);
    let label = if name == default_name {
        default_label.to_string()
    } else {
        name.clone()
    };
    shape.properties.push(ShapeProperty {
        name: name.clone(),
        label: label.clone(),
        prop_type: PropType::String,
        value: default_val.into(),
        ..Default::default()
    });
    (name, label, default_val.into())
}
