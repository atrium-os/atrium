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
use officina_core::history::History;
use officina_core::journal::{self, JournalWriter};
use officina_core::wire::{Reader, Writer};
use officina_diagram::boolean::{boolean_shapes_ops, BoolOp, BooleanError};
use officina_diagram::dimension::{
    create_dimension_line_ops, sync_dimension_geometry, DimensionKind, DimensionUnit, CELL_DIM_KIND,
};
use officina_diagram::journal::{decode_record, encode_record, JournalRecord};
use officina_diagram::layout::{
    align_shapes_ops, auto_layout_ops, distribute_shapes_ops, fit_page_to_content_ops,
    match_size_ops, AlignMode, DistributeAxis, LayoutAlgorithm, LayoutDir, LayoutError,
    LayoutOptions, MatchSizeMode,
};
use officina_diagram::model::{
    Diagram, Fill, Layer, LayerId, Page, PageId, ShapeId, Stencil, Stroke, MAX_LAYERS,
    MAX_NAME_BYTES,
};
use officina_diagram::native;
use officina_diagram::ops::{DiagramOp, LivePreview};
use officina_diagram::path_edit::{fit_freehand_to_shape_ops, PathEditError};
use officina_diagram::routing;
use officina_diagram::shapesheet;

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
                actions = actions.saturating_add(1);
                dirty = true;
            }
            JournalRecord::Undo => {
                if history.undo(&mut diagram).is_some() {
                    actions = actions.saturating_add(1);
                    dirty = true;
                }
            }
            JournalRecord::Redo => {
                if history.redo(&mut diagram).is_some() {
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
    pub page_idx: usize,
    pub history: History<DiagramOp>,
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
        Doc {
            name,
            diagram,
            page_idx: 0,
            history: History::new(),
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
        self.clamp_page_idx();
        let _ = shapesheet::recalc_page(&mut self.diagram, self.page_idx);
        self.dirty = true;
        self.edits = self.edits.saturating_add(1);
        self.generation = self.generation.saturating_add(1);
        self.append_journal(&rec);
    }

    pub fn undo(&mut self) -> bool {
        self.cancel_preview();
        if self.history.undo(&mut self.diagram).is_none() {
            return false;
        }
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
        if self.history.redo(&mut self.diagram).is_none() {
            return false;
        }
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
        let mut all = shape_ids.to_vec();
        if let Some(page) = self.diagram.page(page_id) {
            for c in &page.connects {
                if shape_ids.contains(&c.to_sheet) || shape_ids.contains(&c.from_sheet) {
                    if !all.contains(&c.from_sheet) {
                        all.push(c.from_sheet);
                    }
                }
            }
            for sh in &page.shapes {
                match sh.structure.kind {
                    officina_diagram::model::StructureKind::Container { .. }
                        if sh.structure.members.iter().any(|m| shape_ids.contains(m)) =>
                    {
                        if !all.contains(&sh.id) {
                            all.push(sh.id);
                        }
                    }
                    officina_diagram::model::StructureKind::Callout { target: Some(tid) }
                        if shape_ids.contains(&tid) =>
                    {
                        if !all.contains(&sh.id) {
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

    /// Commits the active `LivePreview` as ONE undoable transaction and journals it.
    pub fn commit_preview(&mut self, label: &str) -> bool {
        let Some(prev) = self.preview.take() else {
            return false;
        };
        let fwd = prev.commit(&mut self.diagram, &mut self.history, label);
        if fwd.is_empty() {
            return false;
        }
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

    pub fn close(mut self) -> io::Result<()> {
        if let Some(a) = self.autosave.take() {
            a.remove()?;
        }
        Ok(())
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
