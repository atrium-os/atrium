//! One open text document: the editor (document, undo, pages) and its autosave
//! (officina.md §4.4), the same scheme as atrium-sheets.
//!
//! **Autosave.** Each document has a private folder holding `base.<g>.owrite`
//! (the document as opened or last made a base) and `journal.<g>`: every action
//! since, appended as it happens (`officina_core::journal`, length and CRC per
//! record). A clean close removes the folder; after a crash [`recover`] loads
//! the base and replays the journal through the editor, so the document comes
//! back as it was on screen, undo steps included. Nothing reaches the user's
//! own file without Save (D9).
//!
//! A journal record is one editor action ([`Logged`]): the ops as applied,
//! whether they joined the action before (a run of typing), and the character
//! attributes interned for them, so the replayed attribute table numbers them
//! the same.

use std::cell::RefCell;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use officina_convert::crypt::CryptError;
use officina_convert::sealed::{self, Protection, Sealer};
use officina_core::journal::{self, JournalWriter};
use officina_core::wire::{Reader, WireError, Writer};
use officina_text::layout::{Fonts, PinnedFonts};
use officina_text::model::TextDoc;
use officina_text::native;
use pergola_richtext::{Editor, Logged};

/// Undo steps kept.
pub const UNDO_LIMIT: usize = 1000;
/// Largest plain-text file opened, in bytes.
pub const MAX_TEXT_FILE: usize = 256 << 20;

const CURRENT: &str = "current";
const META: &str = "name";
const LOCK: &str = "lock";

fn base_path(dir: &Path, g: u64) -> PathBuf {
    dir.join(format!("base.{g}.owrite"))
}

pub fn journal_path(dir: &Path) -> io::Result<PathBuf> {
    Ok(dir.join(format!("journal.{}", generation(dir)?)))
}

fn generation(dir: &Path) -> io::Result<u64> {
    fs::read_to_string(dir.join(CURRENT))?.trim().parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad generation"))
}

fn lock(dir: &Path) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK))?;
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::new(io::ErrorKind::WouldBlock, "another window has this document"));
    }
    Ok(f)
}

/// The pinned fonts, shared by every document in the process.
pub fn fonts() -> Rc<dyn Fonts> {
    thread_local! {
        static F: Rc<dyn Fonts> = Rc::new(PinnedFonts::new().expect("the pinned fonts load"));
    }
    F.with(Rc::clone)
}

#[derive(Debug, Clone, PartialEq)]
enum Record {
    Action(Logged),
    Saved,
}

fn encode(r: &Record) -> Vec<u8> {
    let mut w = Writer::new();
    match r {
        Record::Action(Logged::Run { label, ops, merge, attrs, images }) => {
            w.u8(1);
            w.str(label);
            w.u8(*merge as u8);
            w.var(attrs.len() as u64);
            for a in attrs {
                native::encode_attrs(&mut w, a);
            }
            w.var(ops.len() as u64);
            for op in ops {
                w.bytes(&native::encode_op(op));
            }
            // Pictures last, so records written before them still read.
            if !images.is_empty() {
                w.var(images.len() as u64);
                for (i, img) in images {
                    native::encode_image(&mut w, *i, img);
                }
            }
        }
        Record::Action(Logged::Undo) => w.u8(2),
        Record::Action(Logged::Redo) => w.u8(3),
        Record::Saved => w.u8(5),
    }
    w.into_bytes()
}

/// Decodes a record against the editor's tables as they are now.
fn decode(b: &[u8], attrs: usize, styles: usize) -> Result<Record, WireError> {
    let mut r = Reader::new(b);
    let rec = match r.u8()? {
        1 => {
            let label = r.str("label", 256)?.to_string();
            let merge = match r.u8()? {
                0 => false,
                1 => true,
                _ => return Err(WireError::Invalid("merge")),
            };
            let n = r.count("attributes", native::MAX_ATTRS, 2)?;
            let mut new = Vec::with_capacity(n);
            for _ in 0..n {
                new.push(native::decode_attrs(&mut r)?);
            }
            let k = r.count("ops", 1 << 20, 1)?;
            let mut ops = Vec::with_capacity(k);
            // A style added by one op may be used by the next.
            let mut styles = styles;
            for _ in 0..k {
                let op = native::decode_op(r.bytes("op", 64 << 20)?, attrs + n, styles)?;
                match &op {
                    officina_text::ops::TextOp::SetStyle { id, style: Some(_) } => styles = styles.max(*id as usize + 1),
                    // One more after it (the bound only grows: ids are checked when run).
                    officina_text::ops::TextOp::PlaceStyle { style: Some(_), .. } => styles += 1,
                    _ => {}
                }
                ops.push(op);
            }
            let mut images = Vec::new();
            if !r.is_empty() {
                let n = r.count("pictures", 1 << 16, 4)?;
                for _ in 0..n {
                    images.push(native::decode_image_record(&mut r)?);
                }
            }
            Record::Action(Logged::Run { label, ops, merge, attrs: new, images })
        }
        2 => Record::Action(Logged::Undo),
        3 => Record::Action(Logged::Redo),
        5 => Record::Saved,
        _ => return Err(WireError::Invalid("record")),
    };
    if !r.is_empty() {
        return Err(WireError::Invalid("trailing bytes"));
    }
    Ok(rec)
}

/// A document's autosave folder.
pub struct Autosave {
    dir: PathBuf,
    journal: JournalWriter<File>,
    /// A protected document's key: the base and each record are sealed.
    sealer: Option<Sealer>,
    unsynced: usize,
    _lock: File,
}

impl Autosave {
    /// Starts autosaving `base` (a native file's bytes) into `dir` (created).
    pub fn start(dir: &Path, base: &[u8], name: &str, sealer: Option<&Sealer>) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let sealed;
        let base = match sealer {
            Some(s) => {
                sealed = s.seal(base);
                &sealed[..]
            }
            None => base,
        };
        let l = lock(dir)?;
        let old = generation(dir).ok();
        let g = old.map_or(1, |g| g + 1);
        let tmp = dir.join(".base.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(base)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, base_path(dir, g))?;
        let j = OpenOptions::new().create(true).write(true).truncate(true).open(dir.join(format!("journal.{g}")))?;
        j.sync_all()?;
        fs::write(dir.join(META), name.as_bytes())?;
        let cur = dir.join(".current.tmp");
        {
            let mut c = File::create(&cur)?;
            c.write_all(g.to_string().as_bytes())?;
            c.sync_all()?;
        }
        sync_dir(dir);
        fs::rename(&cur, dir.join(CURRENT))?;
        sync_dir(dir);
        if let Some(o) = old.filter(|&o| o != g) {
            let _ = fs::remove_file(base_path(dir, o));
            let _ = fs::remove_file(dir.join(format!("journal.{o}")));
        }
        Ok(Self { dir: dir.to_path_buf(), journal: JournalWriter::new(j), sealer: sealer.cloned(), unsynced: 0, _lock: l })
    }

    fn resume(dir: &Path, l: File, g: u64, good: u64, sealer: Option<Sealer>) -> io::Result<Self> {
        let mut j = OpenOptions::new().write(true).open(dir.join(format!("journal.{g}")))?;
        j.set_len(good)?;
        j.seek(io::SeekFrom::End(0))?;
        j.sync_all()?;
        Ok(Self { dir: dir.to_path_buf(), journal: JournalWriter::new(j), sealer, unsynced: 0, _lock: l })
    }

    fn append(&mut self, r: &Record) -> io::Result<()> {
        let rec = encode(r);
        match &self.sealer {
            Some(s) => self.journal.append(&s.seal_small(&rec))?,
            None => self.journal.append(&rec)?,
        }
        self.unsynced += 1;
        Ok(())
    }

    /// Makes the records so far durable (every few seconds and on close).
    pub fn sync(&mut self) -> io::Result<()> {
        if self.unsynced > 0 {
            self.journal.flush()?;
            self.journal.get_ref().sync_data()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn remove(self) -> io::Result<()> {
        fs::remove_dir_all(&self.dir)
    }
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Autosave folders under `root` left by documents that did not close cleanly.
pub fn pending(root: &Path) -> Vec<(PathBuf, String)> {
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<(PathBuf, String)> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(CURRENT).is_file() && lock(p).is_ok())
        .map(|p| {
            let name = fs::read_to_string(p.join(META)).unwrap_or_default();
            (p, name)
        })
        .collect();
    out.sort();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovered {
    pub actions: usize,
    pub torn_bytes: usize,
}

/// Whether the autosave folder `dir` is a protected document's (its
/// recovery needs the password).
pub fn recovery_locked(dir: &Path) -> bool {
    let Ok(g) = generation(dir) else { return false };
    let mut head = [0u8; 128];
    File::open(base_path(dir, g)).and_then(|mut f| f.read_exact(&mut head)).is_ok() && sealed::is_sealed(&head)
}

/// Rebuilds the document an autosave folder describes.
pub fn recover(dir: &Path) -> io::Result<(Doc, Recovered)> {
    recover_with(dir, None)
}

/// [`recover`], for a protected document with its password. A wrong one is
/// `PermissionDenied`.
pub fn recover_with(dir: &Path, password: Option<&str>) -> io::Result<(Doc, Recovered)> {
    let l = lock(dir)?;
    let g = generation(dir)?;
    let mut base = fs::read(base_path(dir, g))?;
    let mut protection = None;
    if sealed::is_sealed(&base) {
        let Some(pw) = password else { return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the document is protected with a password")) };
        let (plain, sealer) = sealed::unseal(&base, pw).map_err(|e| match e {
            CryptError::WrongPassword => io::Error::new(io::ErrorKind::PermissionDenied, "that password doesn't open it"),
            e => io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
        })?;
        base = plain;
        protection = Some(Protection { password: pw.to_string(), sealer });
    }
    let loaded = native::load(&base).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let name = fs::read_to_string(dir.join(META)).unwrap_or_else(|_| "Recovered".into());
    let mut doc = Doc::from_text_doc(loaded.doc, &name);
    let data = fs::read(dir.join(format!("journal.{g}"))).unwrap_or_default();
    let replay = journal::read(&data);
    let (mut actions, mut since_save, mut torn) = (0, 0, replay.torn_bytes);
    {
        let mut e = doc.ed.borrow_mut();
        for (i, rec) in replay.records.iter().enumerate() {
            let opened;
            let rec: &[u8] = match &protection {
                Some(p) => match p.sealer.open_small(rec) {
                    Some(r) => {
                        opened = r;
                        &opened
                    }
                    None => &[0xFF],
                },
                None => rec,
            };
            match decode(rec, e.doc.attrs.len(), e.doc.styles.styles.len()) {
                Ok(Record::Saved) => since_save = 0,
                Ok(Record::Action(a)) => {
                    e.replay(a);
                    actions += 1;
                    since_save += 1;
                }
                Err(_) => {
                    torn += replay.records[i..].iter().map(|r| r.len() + 8).sum::<usize>();
                    break;
                }
            }
        }
        e.start_log();
    }
    doc.dirty = since_save > 0;
    doc.autosave = Some(Autosave::resume(dir, l, g, (data.len() - torn) as u64, protection.as_ref().map(|p| p.sealer.clone()))?);
    doc.protection = protection;
    Ok((doc, Recovered { actions, torn_bytes: torn }))
}

/// One open text document.
pub struct Doc {
    pub ed: Rc<RefCell<Editor>>,
    pub name: String,
    /// Changed since the last save.
    pub dirty: bool,
    pub status: String,
    autosave: Option<Autosave>,
    /// The password, while a protected document is open: saves and the
    /// journal are encrypted with it.
    pub protection: Option<Protection>,
    /// Opened from a template (`.dotx`): Save prompts Save As rather than
    /// overwriting the template.
    pub from_template: bool,
}

impl Doc {
    pub fn new(name: &str) -> Self {
        Self::from_text_doc(TextDoc::new(), name)
    }

    pub fn from_text_doc(d: TextDoc, name: &str) -> Self {
        let _ = officina_pdf::install_diagram_renderer();
        let mut e = Editor::new(d, fonts());
        e.history.limit = UNDO_LIMIT;
        // Tracked edits are made as the comment author, dated from this session.
        e.author = crate::app::comment_author().0.into();
        e.now = crate::app::comment_date().into();
        Self { ed: Rc::new(RefCell::new(e)), name: name.into(), dirty: false, status: String::new(), autosave: None, protection: None, from_template: false }
    }

    /// Embeds a validated `.odiagram` vector diagram at the current caret
    /// position as a single undoable, journaled action (in-process, Officina D3).
    pub fn insert_diagram(
        &mut self,
        bytes: impl Into<std::sync::Arc<[u8]>>,
        page_index: u32,
        width_twips: u32,
        height_twips: u32,
        float: Option<officina_text::model::Float>,
    ) -> Result<u32, officina_text::diagram::DiagramError> {
        let _ = officina_pdf::install_diagram_renderer();
        if width_twips == 0
            || width_twips > officina_text::model::MAX_OBJECT_TWIPS
            || height_twips == 0
            || height_twips > officina_text::model::MAX_OBJECT_TWIPS
        {
            return Err(officina_text::diagram::DiagramError::Invalid(
                "diagram dimensions out of bounds".into(),
            ));
        }
        let data = officina_text::diagram::DiagramData::new(bytes, page_index)?;
        let (id, block, at, attr_id, attrs_to_add) = {
            let e = self.ed.borrow();
            let id = e.doc.diagrams.next_id();
            if id as usize >= officina_text::diagram::MAX_DIAGRAMS {
                return Err(officina_text::diagram::DiagramError::TooLarge);
            }
            let pos = e.caret;
            let mut a = e
                .doc
                .para(pos.block)
                .map(|p| e.doc.attrs.get(p.attr_at(pos.at)).clone())
                .unwrap_or_default();
            a.object = None;
            a.note = None;
            a.field = None;
            a.sequence = None;
            a.index_entry = None;
            a.equation = None;
            a.merge_field = None;
            a.deleted = None;
            a.conflict = None;
            a.diagram = Some(officina_text::model::DiagramRef {
                id,
                width: width_twips,
                height: height_twips,
                float,
            });
            let existing = (0..e.doc.attrs.len())
                .find(|&i| e.doc.attrs.get(i as officina_text::model::AttrId) == &a);
            match existing {
                Some(idx) => (id, pos.block as u32, pos.at, idx as officina_text::model::AttrId, Vec::new()),
                None => (
                    id,
                    pos.block as u32,
                    pos.at,
                    e.doc.attrs.len() as officina_text::model::AttrId,
                    vec![a],
                ),
            }
        };
        let ops = vec![
            officina_text::ops::TextOp::SetDiagram { id, diagram: Some(data) },
            officina_text::ops::TextOp::Splice {
                block,
                at,
                del: 0,
                ins: officina_text::ops::Fragment {
                    text: officina_text::model::OBJECT_CHAR.to_string(),
                    runs: vec![(0, attr_id)],
                },
            },
        ];
        self.apply_ops("Insert Diagram", ops, attrs_to_add, Vec::new());
        let next = pergola_richtext::Pos::new(
            block as usize,
            at.saturating_add(officina_text::model::OBJECT_CHAR.len_utf8() as u32),
        );
        self.ed.borrow_mut().set_caret(next, false);
        Ok(id)
    }

    /// Validates, normalizes (cropping `atrium-diagram` selection slices to
    /// their tight bounding box), sizes to the active page's printable area
    /// preserving natural aspect ratio, and embeds a clipboard diagram payload
    /// via [`Doc::insert_diagram`].
    pub fn paste_diagram_bytes(&mut self, bytes: &[u8]) -> Result<u32, String> {
        let prep = crate::clipboard::prepare_diagram_bytes(bytes)?;
        let (content_w, content_h) = {
            let e = self.ed.borrow();
            let pg = e.section_page();
            let w = (pg.width - pg.margin_start - pg.margin_end).max(1440) as u32;
            let h = ((pg.height - pg.margin_top - pg.margin_bottom).max(1440) * 9 / 10) as u32;
            (w, h)
        };
        let (w_twips, h_twips) =
            crate::clipboard::fit_diagram_twips(prep.width_in, prep.height_in, content_w, content_h);
        self.insert_diagram(prep.bytes, 0, w_twips, h_twips, None)
            .map_err(|e| format!("Couldn't paste diagram: {e}"))
    }

    /// A native file.
    pub fn from_native(name: &str, data: &[u8]) -> Result<Self, native::LoadError> {
        Ok(Self::from_text_doc(native::load(data)?.doc, name))
    }

    /// Plain text: a paragraph per line (UTF-8, or Windows-1252 when it isn't).
    pub fn from_text(name: &str, data: &[u8]) -> Result<Self, String> {
        if data.len() > MAX_TEXT_FILE {
            return Err("the file is over 256 MiB".into());
        }
        let text = match std::str::from_utf8(data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data)) {
            Ok(s) => s.to_string(),
            Err(_) => data.iter().map(|&b| cp1252(b)).collect(),
        };
        let mut d = TextDoc::new();
        d.blocks.remove(0);
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let clean: String = line.chars().filter(|&c| !c.is_control() || c == '\t').collect();
            d.push_para(&clean, 0, vec![]);
        }
        Ok(Self::from_text_doc(d, name))
    }

    /// Starts the autosave journal in `dir`, from the document as it is.
    pub fn autosave_to(&mut self, dir: &Path) -> io::Result<()> {
        if let Some(a) = self.autosave.take() {
            a.remove()?;
        }
        let base = self.native_bytes();
        self.autosave = Some(Autosave::start(dir, &base, &self.name, self.protection.as_ref().map(|p| &p.sealer))?);
        self.ed.borrow_mut().start_log();
        Ok(())
    }

    /// Sets, changes (keeping the key) or removes the password; the
    /// journal starts again, sealed or not, in place of the old one.
    pub fn set_password(&mut self, password: Option<&str>) -> io::Result<()> {
        match (password, &mut self.protection) {
            (Some(pw), Some(p)) => p.change(pw),
            (Some(pw), None) => self.protection = Some(Protection::new(pw)),
            (None, _) => self.protection = None,
        }
        if let Some(dir) = self.autosave.as_ref().map(|a| a.dir.clone()) {
            self.sync_log();
            let dirty = self.dirty;
            self.autosave_to(&dir)?;
            self.dirty = dirty;
        }
        Ok(())
    }

    /// The native file's bytes as saved: sealed when protected.
    pub fn stored_native(&self) -> Vec<u8> {
        let b = self.native_bytes();
        match &self.protection {
            Some(p) => p.sealer.seal(&b),
            None => b,
        }
    }

    pub fn autosave(&mut self) -> Option<&mut Autosave> {
        self.autosave.as_mut()
    }

    /// Journals what the editor did since the last call; true if anything.
    pub fn sync_log(&mut self) -> bool {
        let log = self.ed.borrow_mut().take_log();
        if log.is_empty() {
            return false;
        }
        for a in log {
            if let Some(s) = &mut self.autosave {
                if let Err(e) = s.append(&Record::Action(a)) {
                    self.status = format!("Autosave failed: {e}");
                }
            }
        }
        self.dirty = true;
        true
    }

    /// Runs `ops` on the editor as a single undoable step and journals it.
    pub fn apply_ops(
        &mut self,
        label: &str,
        ops: Vec<officina_text::ops::TextOp>,
        attrs: Vec<officina_text::model::CharAttrs>,
        images: Vec<(u32, officina_text::model::ImageData)>,
    ) -> bool {
        if ops.is_empty() && attrs.is_empty() && images.is_empty() {
            return false;
        }
        let logged = Logged::Run { label: label.to_string(), ops, merge: false, attrs, images };
        self.ed.borrow_mut().replay(logged.clone());
        if let Some(s) = &mut self.autosave {
            if let Err(e) = s.append(&Record::Action(logged)) {
                self.status = format!("Autosave failed: {e}");
            }
        }
        self.dirty = true;
        true
    }

    /// The user's file now holds the document.
    pub fn saved(&mut self) -> io::Result<()> {
        self.sync_log();
        if let Some(a) = &mut self.autosave {
            a.append(&Record::Saved)?;
            a.sync()?;
        }
        self.dirty = false;
        Ok(())
    }

    /// A clean close: the autosave folder goes.
    pub fn close(mut self) -> io::Result<()> {
        match self.autosave.take() {
            Some(a) => a.remove(),
            None => Ok(()),
        }
    }

    pub fn native_bytes(&self) -> Vec<u8> {
        let e = self.ed.borrow();
        let cps: Vec<_> = if e.pages.done() { e.pages.pages().iter().map(|p| p.start).collect() } else { Vec::new() };
        native::save_to_vec(&e.doc, &cps)
    }

    /// The text, a line per paragraph.
    pub fn plain_text(&self) -> String {
        let e = self.ed.borrow();
        let mut s = String::new();
        for b in e.doc.blocks.iter() {
            if let Some(p) = b.as_para() {
                s.push_str(&p.text.replace('\u{2028}', "\n"));
                s.push('\n');
            }
        }
        s
    }
}

/// Windows-1252 to Unicode.
fn cp1252(b: u8) -> char {
    const HI: [u16; 32] = [0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD, 0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178];
    match b {
        0x80..=0x9F => char::from_u32(HI[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}'),
        _ => b as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pergola::event::{Key, Modifiers};
    use pergola_richtext::Pos;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("atrium-write-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn a_journal_record_carries_its_pictures() {
        let img = officina_text::model::ImageData { bytes: std::sync::Arc::from(&b"\x89PNG...."[..]), width: 3, height: 2 };
        let rec = Record::Action(Logged::Run { label: "Insert Picture".into(), ops: vec![], merge: false, attrs: vec![], images: vec![(0, img.clone())] });
        match decode(&encode(&rec), 1, 1).unwrap() {
            Record::Action(Logged::Run { images, .. }) => assert_eq!(images, vec![(0, img)]),
            _ => panic!("not a run"),
        }
        // A record from before pictures still reads.
        let old = Record::Action(Logged::Run { label: "Typing".into(), ops: vec![], merge: true, attrs: vec![], images: vec![] });
        assert!(matches!(decode(&encode(&old), 1, 1), Ok(Record::Action(Logged::Run { .. }))));
    }

    const NO: Modifiers = Modifiers { shift: false, ctrl: false, alt: false, meta: false };
    const CTRL: Modifiers = Modifiers { shift: false, ctrl: true, alt: false, meta: false };

    fn key(d: &mut Doc, k: Key, m: Modifiers, c: &str) {
        d.ed.borrow_mut().key(k, m, c, 0);
        d.sync_log();
    }

    #[test]
    fn a_crash_keeps_drawn_shapes() {
        let dir = tmp("shapes");
        let mut d = Doc::from_text("notes.txt", b"first line\n").unwrap();
        d.autosave_to(&dir).unwrap();
        d.ed.borrow_mut().set_caret(Pos::new(0, 5), false);
        assert!(d.ed.borrow_mut().insert_shape("rightArrow"));
        d.sync_log();
        assert!(d.ed.borrow_mut().set_shape_text("Go"));
        d.sync_log();
        assert!(d.ed.borrow_mut().set_shape("Fill", |s| s.fill = Some(0xC00000)));
        d.sync_log();
        d.autosave().unwrap().sync().unwrap();
        let want: Vec<_> = d.ed.borrow().doc.shapes.iter().map(|(i, s)| (i, (**s).clone())).collect();
        std::mem::forget(d);
        let copy = tmp("shapes-copy");
        fs::create_dir_all(&copy).unwrap();
        for e in fs::read_dir(&dir).unwrap().flatten() {
            if e.file_name() != LOCK {
                fs::copy(e.path(), copy.join(e.file_name())).unwrap();
            }
        }
        let (r, _) = recover(&copy).unwrap();
        let got: Vec<_> = r.ed.borrow().doc.shapes.iter().map(|(i, s)| (i, (**s).clone())).collect();
        assert_eq!(got, want);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.fill, Some(0xC00000));
        r.close().unwrap();
    }

    #[test]
    fn a_crash_keeps_style_changes() {
        let dir = tmp("styles");
        let mut d = Doc::from_text("notes.txt", b"first line\nsecond\n").unwrap();
        d.autosave_to(&dir).unwrap();
        {
            let mut e = d.ed.borrow_mut();
            e.set_caret(Pos::new(0, 0), false);
            e.set_caret(Pos::new(0, 5), true);
            e.format("Bold", |a| a.bold = Some(true));
        }
        d.sync_log();
        // A new style and the paragraph on it in one step (the journal must
        // know the style before the paragraph names it), then a change.
        let id = d.ed.borrow_mut().new_style_from_selection("Lead").unwrap();
        d.sync_log();
        assert!(d.ed.borrow_mut().change_style("Style", id, |s| s.para.space_after = Some(480)));
        d.sync_log();
        // Heading 1 deleted, put back by undo, deleted again: Lead moves down.
        d.ed.borrow_mut().delete_style(1).unwrap();
        d.sync_log();
        d.ed.borrow_mut().undo();
        d.sync_log();
        d.ed.borrow_mut().redo();
        d.sync_log();
        let id = id - 1;
        d.autosave().unwrap().sync().unwrap();
        let want = d.ed.borrow().doc.styles.styles.clone();
        std::mem::forget(d);
        let copy = tmp("styles-copy");
        fs::create_dir_all(&copy).unwrap();
        for e in fs::read_dir(&dir).unwrap().flatten() {
            if e.file_name() != LOCK {
                fs::copy(e.path(), copy.join(e.file_name())).unwrap();
            }
        }
        let (r, _) = recover(&copy).unwrap();
        assert_eq!(r.ed.borrow().doc.styles.styles, want);
        assert_eq!(r.ed.borrow().doc.para(0).unwrap().style, id);
        assert_eq!(want[id as usize].para.space_after, Some(480));
        r.close().unwrap();
    }

    #[test]
    fn a_crash_loses_nothing_typed() {
        let dir = tmp("crash");
        let mut d = Doc::from_text("notes.txt", b"first line\nsecond line\n").unwrap();
        d.autosave_to(&dir).unwrap();
        d.ed.borrow_mut().set_caret(Pos::new(1, 6), false);
        for c in "and more ".chars() {
            key(&mut d, Key::Char, NO, &c.to_string());
        }
        key(&mut d, Key::Enter, NO, "");
        d.ed.borrow_mut().set_caret(Pos::new(0, 0), false);
        d.ed.borrow_mut().set_caret(Pos::new(0, 5), true);
        key(&mut d, Key::Char, CTRL, "b");
        key(&mut d, Key::Char, CTRL, "z");
        key(&mut d, Key::Char, CTRL, "y");
        d.autosave().unwrap().sync().unwrap();
        let want = d.plain_text();
        let want_runs = d.ed.borrow().doc.para(0).unwrap().runs.clone();
        // The window dies here: no close.
        std::mem::forget(d);
        // A torn last record is cut off.
        let j = journal_path(&dir).unwrap();
        let mut f = OpenOptions::new().append(true).open(&j).unwrap();
        f.write_all(&[9, 0, 0, 0, 1, 2]).unwrap();
        drop(f);
        // The lock is still held by the forgotten document in this process;
        // a new process would get it. Release it as the exit would.
        let (r, rec) = {
            // flock locks belong to the open file description: open the lock
            // file again and unlock that holder by closing its descriptor is
            // not possible here, so test recovery through a copy.
            let copy = tmp("crash-copy");
            fs::create_dir_all(&copy).unwrap();
            for e in fs::read_dir(&dir).unwrap().flatten() {
                if e.file_name() != LOCK {
                    fs::copy(e.path(), copy.join(e.file_name())).unwrap();
                }
            }
            recover(&copy).unwrap()
        };
        assert_eq!(r.plain_text(), want);
        assert_eq!(r.ed.borrow().doc.para(0).unwrap().runs.len(), want_runs.len());
        assert!(r.dirty);
        assert_eq!(rec.torn_bytes, 6);
        assert!(rec.actions >= 4);
        // Undo runs back to the file as opened.
        while r.ed.borrow_mut().undo() {}
        assert_eq!(r.plain_text(), "first line\nsecond line\n\n");
        r.close().unwrap();
    }

    #[test]
    fn saving_marks_clean_and_native_round_trips() {
        let dir = tmp("save");
        let mut d = Doc::new("Untitled");
        d.autosave_to(&dir).unwrap();
        key(&mut d, Key::Char, NO, "H");
        key(&mut d, Key::Char, NO, "i");
        assert!(d.dirty);
        let bytes = d.native_bytes();
        d.saved().unwrap();
        assert!(!d.dirty);
        let back = Doc::from_native("x.owrite", &bytes).unwrap();
        assert_eq!(back.plain_text(), "Hi\n");
        d.close().unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn a_protected_document_keeps_nothing_in_the_clear() {
        let dir = tmp("protected");
        let mut d = Doc::from_text("secret.txt", b"launch codes\n").unwrap();
        d.autosave_to(&dir).unwrap();
        d.set_password(Some("correct horse")).unwrap();
        d.ed.borrow_mut().set_caret(Pos::new(0, 12), false);
        for c in " zebra".chars() {
            key(&mut d, Key::Char, NO, &c.to_string());
        }
        d.autosave().unwrap().sync().unwrap();
        let want = d.plain_text();
        // Nothing in the folder holds the words.
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let b = fs::read(e.path()).unwrap();
            assert!(!b.windows(6).any(|w| w == b"launch" || w == b" zebra"), "{:?}", e.path());
        }
        // The saved native file is sealed and opens only with the password.
        let file = d.stored_native();
        assert!(officina_convert::sealed::is_sealed(&file));
        use crate::files::load_with;
        use officina_convert::launch::ConvertError;
        assert!(matches!(load_with("s.owrite", &file, None), Err(ConvertError::NeedsPassword)));
        assert!(matches!(load_with("s.owrite", &file, Some("wrong")), Err(ConvertError::WrongPassword)));
        let opened = load_with("s.owrite", &file, Some("correct horse")).unwrap();
        assert_eq!(opened.plain_text(), want);
        assert!(opened.protection.is_some());
        std::mem::forget(d);
        let copy = tmp("protected-copy");
        fs::create_dir_all(&copy).unwrap();
        for e in fs::read_dir(&dir).unwrap().flatten() {
            if e.file_name() != LOCK {
                fs::copy(e.path(), copy.join(e.file_name())).unwrap();
            }
        }
        assert!(recovery_locked(&copy));
        assert_eq!(recover(&copy).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(recover_with(&copy, Some("nope")).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        let (r, rec) = recover_with(&copy, Some("correct horse")).unwrap();
        assert_eq!(r.plain_text(), want);
        assert_eq!(rec.actions, 6);
        assert!(r.protection.is_some());
        // Removing the password writes the journal in the clear again.
        let mut r = r;
        r.set_password(None).unwrap();
        assert!(!recovery_locked(&copy));
        r.close().unwrap();
    }

    #[test]
    fn text_files_in_utf8_and_windows_1252() {
        let d = Doc::from_text("a.txt", "naïve\r\ncafé".as_bytes()).unwrap();
        assert_eq!(d.plain_text(), "naïve\ncafé\n");
        let d = Doc::from_text("b.txt", b"caf\xe9 \x93quoted\x94").unwrap();
        assert_eq!(d.plain_text(), "café “quoted”\n");
    }

    #[test]
    fn embedded_diagram_round_trips_paints_vectors_and_rejects_malformed() {
        use officina_diagram::model::{
            rgb, Color, Connect, Diagram, Fill, Shape, ShapeText, Stroke, FROM_PART_BEGIN,
            FROM_PART_END, TO_PART_WHOLE_SHAPE,
        };
        use officina_diagram::native::write_diagram;
        use officina_diagram::routing::reroute_connected;
        use officina_text::layout::{LayoutCache, PinnedFonts};
        use officina_text::lists::Numbering;
        use officina_text::paginate::Paginator;
        use officina_text::paint::{paint_page, Item};

        // Build a multi-shape glued diagram with arrowheads and text labels.
        let mut diag = Diagram::new();
        let a_id = diag.alloc_id();
        let b_id = diag.alloc_id();
        let c_id = diag.alloc_id();
        let mut a = Shape::new_rect(a_id, 1.5, 4.0, 2.0, 1.0);
        a.style.fill = Some(Fill::Solid(Color::Rgba(rgb(0x44, 0x72, 0xC4))));
        a.text = ShapeText::plain("Client");
        let mut b = Shape::new_rect(b_id, 5.5, 4.0, 2.0, 1.0);
        b.style.fill = Some(Fill::Solid(Color::Rgba(rgb(0x70, 0xAD, 0x47))));
        b.text = ShapeText::plain("Service");
        let mut conn = Shape::new_connector(c_id, 2.5, 4.0, 4.5, 4.0);
        let mut cst = conn.style.stroke.unwrap_or_else(Stroke::default);
        cst.end_arrow = 4; // stealth arrowhead
        cst.width_pt = 2.0;
        conn.style.stroke = Some(cst);
        conn.text = ShapeText::plain("RPC");
        let page = &mut diag.pages[0];
        page.add_shape(a);
        page.add_shape(b);
        page.add_shape(conn);
        page.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "BeginX".into(),
            from_part: FROM_PART_BEGIN,
            to_sheet: a_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        page.connects.push(Connect {
            from_sheet: c_id,
            from_cell: "EndX".into(),
            from_part: FROM_PART_END,
            to_sheet: b_id,
            to_cell: "PinX".into(),
            to_part: TO_PART_WHOLE_SHAPE,
        });
        let _ = reroute_connected(page, &[a_id, b_id]);
        let odiagram = write_diagram(&diag, None).unwrap();

        // Embed in Write Doc, verify .owrite round-trip, vector paint items, and PDF export.
        let mut wdoc = Doc::new("arch.owrite");
        let did = wdoc.insert_diagram(odiagram.clone(), 0, 5760, 3600, None).unwrap();
        assert_eq!(did, 0);
        let saved = wdoc.native_bytes();
        let reloaded = Doc::from_native("arch.owrite", &saved).unwrap();
        let tdoc = reloaded.ed.borrow().doc.clone();
        assert_eq!(tdoc.diagrams.get(did).unwrap().bytes(), odiagram.as_slice());

        let fonts = PinnedFonts::new().unwrap();
        let mut cache = LayoutCache::default();
        let mut pager = Paginator::new(&tdoc);
        while !pager.run(&tdoc, &mut cache, &fonts, 16) {}
        let pages = pager.pages();
        let numbering = Numbering::build(&tdoc);
        let items = paint_page(&tdoc, pages, 0, pager.width(), &mut cache, &fonts, &numbering, "1");
        let path_count = items.iter().filter(|it| matches!(it, Item::Path { .. })).count();
        let glyph_text: String = items
            .iter()
            .filter_map(|it| match it {
                Item::Glyphs(r) => Some(r.text.as_str()),
                _ => None,
            })
            .collect();
        // Expect >= 4 paths (two boxes, connector shaft, filled arrowhead).
        assert!(path_count >= 4, "expected vector diagram paths, got {path_count}");
        assert!(glyph_text.contains("Client"), "missing diagram label 'Client' in {glyph_text:?}");
        assert!(glyph_text.contains("Service"), "missing diagram label 'Service' in {glyph_text:?}");

        // Export to PDF cleanly via officina-pdf.
        let (pdf_bytes, stats) = officina_pdf::export(
            &tdoc,
            &fonts,
            &fonts,
            &officina_pdf::Info { title: "Arch".into() },
            Vec::new(),
            &mut |_, _| {},
        )
        .unwrap();
        assert!(pdf_bytes.starts_with(b"%PDF"));
        assert_eq!(stats.pages, 1);

        // Malformed .odiagram payloads fail cleanly without panic.
        assert!(wdoc.insert_diagram(Vec::new(), 0, 1440, 1440, None).is_err());
        assert!(wdoc.insert_diagram(b"garbage bytes".to_vec(), 0, 1440, 1440, None).is_err());
        assert!(wdoc.insert_diagram(odiagram.clone(), 9, 1440, 1440, None).is_err());
        let mut corrupted = odiagram;
        corrupted[24] ^= 0xFF;
        assert!(wdoc.insert_diagram(corrupted, 0, 1440, 1440, None).is_err());
    }
}
