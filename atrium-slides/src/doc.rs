//! One open deck: the deck, its undo history, and its autosave (officina.md
//! §4.4), as Sheets and Write keep theirs.
//!
//! **Autosave.** Each document has a private folder holding `base.<g>.oslides`
//! (the deck as opened) and `journal.<g>`, every action since, appended as it
//! happens. A clean close removes the folder; after a crash [`recover`] loads
//! the base and replays the journal through the same history.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use officina_convert::crypt::CryptError;
use officina_convert::sealed::{self, Protection, Sealer};
use officina_core::history::{History, Op};
use officina_core::journal::{self, JournalWriter};
use officina_core::wire::{Reader, WireError, Writer};
use officina_slides::model::{Deck, MediaId, SlideId};
use officina_slides::native;
use officina_slides::ops::DeckOp;

pub const UNDO_LIMIT: usize = 1000;

const CURRENT: &str = "current";
const META: &str = "name";
const LOCK: &str = "lock";

fn base_path(dir: &Path, g: u64) -> PathBuf {
    dir.join(format!("base.{g}.oslides"))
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

/// One record: one user action. A run's ops are deck journal records
/// ([`native::encode_record`]), each taken right after its op applied.
#[derive(Debug, Clone, PartialEq)]
enum Record {
    Run { label: String, ops: Vec<Vec<u8>> },
    /// More ops for the last action (a run of typing).
    Extend { ops: Vec<Vec<u8>> },
    Undo,
    Redo,
    Saved,
    /// A picture or video added to the deck's media, under its id.
    Media { id: u32, mime: String, bytes: Vec<u8> },
}

/// The largest media item a journal record holds.
pub const MAX_MEDIA: usize = 60 << 20;

impl Record {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        let ops = |w: &mut Writer, ops: &[Vec<u8>]| {
            w.var(ops.len() as u64);
            for o in ops {
                w.bytes(o);
            }
        };
        match self {
            Record::Run { label, ops: o } => {
                w.u8(1);
                w.str(label);
                ops(&mut w, o);
            }
            Record::Extend { ops: o } => {
                w.u8(5);
                ops(&mut w, o);
            }
            Record::Undo => w.u8(2),
            Record::Redo => w.u8(3),
            Record::Saved => w.u8(4),
            Record::Media { id, mime, bytes } => {
                w.u8(6);
                w.var(*id as u64);
                w.str(mime);
                w.bytes(bytes);
            }
        }
        w.into_bytes()
    }

    fn decode(b: &[u8]) -> Result<Self, WireError> {
        let mut r = Reader::new(b);
        let ops = |r: &mut Reader| -> Result<Vec<Vec<u8>>, WireError> {
            let n = r.count("ops", 1 << 20, 1)?;
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(r.bytes("op", 64 << 20)?.to_vec());
            }
            Ok(v)
        };
        let rec = match r.u8()? {
            1 => {
                let label = r.str("label", 256)?.to_string();
                Record::Run { label, ops: ops(&mut r)? }
            }
            5 => Record::Extend { ops: ops(&mut r)? },
            2 => Record::Undo,
            3 => Record::Redo,
            4 => Record::Saved,
            6 => {
                let id = u32::try_from(r.var()?).map_err(|_| WireError::Invalid("media id"))?;
                let mime = r.str("mime", 256)?.to_string();
                Record::Media { id, mime, bytes: r.bytes("media", MAX_MEDIA as u64)?.to_vec() }
            }
            _ => return Err(WireError::Invalid("record")),
        };
        if !r.is_empty() {
            return Err(WireError::Invalid("trailing bytes"));
        }
        Ok(rec)
    }
}

/// A document's autosave folder.
pub struct Autosave {
    dir: PathBuf,
    journal: JournalWriter<File>,
    /// A protected deck's key: the base and each record are sealed.
    sealer: Option<Sealer>,
    unsynced: usize,
    _lock: File,
    /// The generation of the base and journal in use.
    g: u64,
    /// The base still being written (a big deck's takes a while): the
    /// folder counts for recovery once it is done.
    base: Option<std::thread::JoinHandle<io::Result<()>>>,
}

/// Makes generation `g` (its base and journal in place) the current one and
/// removes the one before.
fn commit(dir: &Path, g: u64, old: Option<u64>) -> io::Result<()> {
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
    Ok(())
}

impl Autosave {
    /// Starts an autosave folder for `deck`. The base is written on a
    /// thread (copying a 2 GB deck takes seconds); the journal takes
    /// records at once, and the folder is found by [`pending`] once the
    /// base is in place.
    pub fn start(dir: &Path, deck: &Deck, name: &str, sealer: Option<&Sealer>) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let l = lock(dir)?;
        let old = generation(dir).ok();
        let g = old.map(|g| g + 1).unwrap_or(1);
        let j = OpenOptions::new().create(true).write(true).truncate(true).open(dir.join(format!("journal.{g}")))?;
        j.sync_all()?;
        fs::write(dir.join(META), name.as_bytes())?;
        let (deck, d, seal) = (deck.clone(), dir.to_path_buf(), sealer.cloned());
        let base = std::thread::Builder::new().name("autosave base".into()).spawn(move || {
            let tmp = d.join(".base.tmp");
            let f = File::create(&tmp)?;
            let f = match seal {
                Some(s) => {
                    let mut f = f;
                    f.write_all(&s.seal(&native::save_to_vec(&deck)))?;
                    f
                }
                None => native::save(&deck, io::BufWriter::with_capacity(1 << 20, f))?.into_inner().map_err(|e| e.into_error())?,
            };
            f.sync_all()?;
            fs::rename(&tmp, base_path(&d, g))?;
            commit(&d, g, old)
        })?;
        Ok(Self { dir: dir.to_path_buf(), journal: JournalWriter::new(j), sealer: sealer.cloned(), unsynced: 0, _lock: l, g, base: Some(base) })
    }

    /// Waits for the base to be written.
    pub fn settle(&mut self) -> io::Result<()> {
        match self.base.take() {
            Some(h) => h.join().unwrap_or_else(|_| Err(io::Error::other("autosave base thread panicked"))),
            None => Ok(()),
        }
    }

    /// The deck was saved as `file` (a complete `.oslides`, in this folder):
    /// it becomes the base, with an empty journal.
    pub fn rebase(&mut self, file: &Path) -> io::Result<()> {
        let _ = self.settle();
        let (old, g) = (Some(self.g), self.g + 1);
        fs::rename(file, base_path(&self.dir, g))?;
        let j = OpenOptions::new().create(true).write(true).truncate(true).open(self.dir.join(format!("journal.{g}")))?;
        j.sync_all()?;
        commit(&self.dir, g, old)?;
        self.journal = JournalWriter::new(j);
        self.unsynced = 0;
        self.g = g;
        Ok(())
    }

    fn resume(dir: &Path, l: File, g: u64, good: u64, sealer: Option<Sealer>) -> io::Result<Self> {
        let mut j = OpenOptions::new().write(true).open(dir.join(format!("journal.{g}")))?;
        j.set_len(good)?;
        j.seek(io::SeekFrom::End(0))?;
        j.sync_all()?;
        Ok(Self { dir: dir.to_path_buf(), journal: JournalWriter::new(j), sealer, unsynced: 0, _lock: l, g, base: None })
    }

    fn append(&mut self, r: &Record) -> io::Result<()> {
        let rec = r.encode();
        match &self.sealer {
            Some(s) => self.journal.append(&s.seal_small(&rec))?,
            None => self.journal.append(&rec)?,
        }
        self.unsynced += 1;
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

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn remove(mut self) -> io::Result<()> {
        let _ = self.settle();
        fs::remove_dir_all(&self.dir)
    }
}

fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Autosave folders under `root` left by decks that did not close cleanly.
pub fn pending(root: &Path) -> Vec<(PathBuf, String)> {
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut out: Vec<(PathBuf, String)> = rd.flatten().map(|e| e.path()).filter(|p| p.join(CURRENT).is_file() && lock(p).is_ok()).map(|p| (p.clone(), fs::read_to_string(p.join(META)).unwrap_or_default())).collect();
    out.sort();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovered {
    pub actions: usize,
    pub torn_bytes: usize,
}

/// Whether the autosave folder `dir` is a protected deck's (its recovery
/// needs the password).
pub fn recovery_locked(dir: &Path) -> bool {
    let Ok(g) = generation(dir) else { return false };
    let mut head = [0u8; 128];
    File::open(base_path(dir, g)).and_then(|mut f| f.read_exact(&mut head)).is_ok() && sealed::is_sealed(&head)
}

/// Rebuilds the deck an autosave folder describes.
pub fn recover(dir: &Path) -> io::Result<(Doc, Recovered)> {
    recover_with(dir, None)
}

/// [`recover`], for a protected deck with its password. A wrong one is
/// `PermissionDenied`.
pub fn recover_with(dir: &Path, password: Option<&str>) -> io::Result<(Doc, Recovered)> {
    let l = lock(dir)?;
    let g = generation(dir)?;
    let mut protection = None;
    let deck = if recovery_locked(dir) {
        let Some(pw) = password else { return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the deck is protected with a password")) };
        let (plain, sealer) = sealed::unseal(&fs::read(base_path(dir, g))?, pw).map_err(|e| match e {
            CryptError::WrongPassword => io::Error::new(io::ErrorKind::PermissionDenied, "that password doesn't open it"),
            e => io::Error::new(io::ErrorKind::InvalidData, e.to_string()),
        })?;
        protection = Some(Protection { password: pw.to_string(), sealer });
        native::load(Arc::new(plain))
    } else {
        native::load(Arc::new(crate::mapped::Mapped::new(&File::open(base_path(dir, g))?)?))
    };
    let deck = deck.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let name = fs::read_to_string(dir.join(META)).unwrap_or_else(|_| "Recovered".into());
    let mut doc = Doc::from_deck(deck, &name);
    let data = fs::read(dir.join(format!("journal.{g}"))).unwrap_or_default();
    let replay = journal::read(&data);
    let (mut actions, mut since_save, mut torn) = (0, 0, replay.torn_bytes);
    for (i, rec) in replay.records.iter().enumerate() {
        let opened = match &protection {
            Some(p) => p.sealer.open_small(rec),
            None => Some(rec.to_vec()),
        };
        match opened.and_then(|rec| Record::decode(&rec).ok()).filter(|r| doc.replay(r.clone())) {
            Some(Record::Saved) => since_save = 0,
            Some(_) => {
                actions += 1;
                since_save += 1;
            }
            None => {
                torn += replay.records[i..].iter().map(|r| r.len() + 8).sum::<usize>();
                break;
            }
        }
    }
    doc.dirty = since_save > 0;
    doc.autosave = Some(Autosave::resume(dir, l, g, (data.len() - torn) as u64, protection.as_ref().map(|p| p.sealer.clone()))?);
    doc.protection = protection;
    Ok((doc, Recovered { actions, torn_bytes: torn }))
}

/// One open deck.
pub struct Doc {
    pub deck: Deck,
    pub history: History<DeckOp>,
    pub name: String,
    pub dirty: bool,
    /// The slide on screen.
    pub current: usize,
    autosave: Option<Autosave>,
    pub status: String,
    /// The fidelity notes of the import that made this document.
    pub notes: Vec<String>,
    /// Bumped on every change (thumbnails and caches key on it with the slide).
    pub generation: u64,
    /// The slides each change touched, for the thumbnail cache.
    pub touched: Vec<SlideId>,
    /// The run of typing the last action is: (label, slide, shape).
    typing: Option<(String, SlideId, u32)>,
    /// The password, while a protected deck is open: saves and the journal
    /// are encrypted with it.
    pub protection: Option<Protection>,
}

impl Doc {
    /// A new deck: a title slide.
    pub fn new(name: &str) -> Self {
        let mut deck = Deck::new();
        if let Some(l) = deck.layout_of_kind("title").map(|l| l.id) {
            let s = officina_slides::ops::new_slide(&mut deck, l);
            deck.push_slide(s);
        }
        Self::from_deck(deck, name)
    }

    pub fn from_deck(deck: Deck, name: &str) -> Self {
        let mut history = History::new();
        history.limit = UNDO_LIMIT;
        Doc { deck, history, name: name.into(), dirty: false, current: 0, autosave: None, status: String::new(), notes: Vec::new(), generation: 0, touched: Vec::new(), typing: None, protection: None }
    }

    /// Opens the `.oslides` in `f` mapped: only its index, deck and masters
    /// are read now (§9.3).
    pub fn from_file(name: &str, f: &File) -> Result<Self, String> {
        let map = crate::mapped::Mapped::new(f).map_err(|e| e.to_string())?;
        let deck = native::load(Arc::new(map)).map_err(|e| e.to_string())?;
        Ok(Self::from_deck(deck, name))
    }

    /// Writes the deck to the new file `path` (streamed: nothing the size of
    /// the deck is held in memory) and maps the deck from it, so the file it
    /// came from can be written over. The caller copies `path` where the
    /// deck goes and then hands it to [`Doc::saved_as`].
    ///
    /// A protected deck's file is sealed: it is made in memory, and the deck
    /// is held in memory from then on (never mapped from a file it may be
    /// saved over).
    pub fn spool(&mut self, path: &Path) -> io::Result<File> {
        let f = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        if let Some(p) = &self.protection {
            let plain = native::save_to_vec(&self.deck);
            let r = (|| {
                let mut f = f;
                f.write_all(&p.sealer.seal(&plain))?;
                f.sync_all()?;
                Ok::<_, io::Error>(f)
            })();
            if r.is_err() {
                let _ = fs::remove_file(path);
            }
            let f = r?;
            self.deck = native::load(Arc::new(plain)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            return Ok(f);
        }
        let r = (|| {
            let f = native::save(&self.deck, io::BufWriter::with_capacity(1 << 20, f))?.into_inner().map_err(|e| e.into_error())?;
            f.sync_all()?;
            let map = crate::mapped::Mapped::new(&f)?;
            let deck = native::load(Arc::new(map)).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            Ok::<_, io::Error>((f, deck))
        })();
        match r {
            Ok((f, deck)) => {
                self.deck = deck;
                Ok(f)
            }
            Err(e) => {
                let _ = fs::remove_file(path);
                Err(e)
            }
        }
    }

    /// A folder for [`Doc::spool`]'s file: the autosave folder (so the saved
    /// file can become its base), else the system's temporary folder.
    pub fn spool_path(&self) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = self.autosave.as_ref().map(|a| a.dir.clone()).unwrap_or_else(std::env::temp_dir);
        dir.join(format!(".save.{}.{n}.oslides", std::process::id()))
    }

    /// The deck is saved, and `spooled` (from [`Doc::spool`]) holds it: it
    /// becomes the autosave base, else it is removed (the deck stays mapped).
    pub fn saved_as(&mut self, spooled: &Path) -> io::Result<()> {
        self.dirty = false;
        match &mut self.autosave {
            Some(a) if spooled.parent() == Some(a.dir.as_path()) => a.rebase(spooled),
            _ => {
                let _ = fs::remove_file(spooled);
                self.saved()
            }
        }
    }

    pub fn from_native(name: &str, data: Vec<u8>) -> Result<Self, String> {
        let deck = native::load(Arc::new(data)).map_err(|e| e.to_string())?;
        Ok(Self::from_deck(deck, name))
    }

    pub fn autosave_to(&mut self, dir: &Path) -> io::Result<()> {
        if let Some(a) = self.autosave.take() {
            a.remove()?;
        }
        self.autosave = Some(Autosave::start(dir, &self.deck, &self.name, self.protection.as_ref().map(|p| &p.sealer))?);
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
            self.autosave_to(&dir)?;
        }
        Ok(())
    }

    pub fn autosave(&mut self) -> Option<&mut Autosave> {
        self.autosave.as_mut()
    }

    fn journal(&mut self, r: &Record) {
        if let Some(a) = &mut self.autosave {
            if let Err(e) = a.append(r) {
                self.status = format!("Autosave failed: {e}");
            }
        }
    }

    fn note_touch(&mut self, op: &DeckOp) {
        use officina_slides::ops::Target;
        self.generation += 1;
        match op {
            DeckOp::SetSlide { id, .. } | DeckOp::MoveSlide { id, .. } | DeckOp::RemoveSlide { id } => self.touched.push(*id),
            DeckOp::InsertSlide { slide, .. } => self.touched.push(slide.id),
            DeckOp::InsertShape { target: Target::Slide(id), .. } | DeckOp::RemoveShape { target: Target::Slide(id), .. } | DeckOp::SetShape { target: Target::Slide(id), .. } | DeckOp::MoveShape { target: Target::Slide(id), .. } | DeckOp::Text { target: Target::Slide(id), .. } => self.touched.push(*id),
            // Masters, layouts, the theme: every slide may change.
            _ => self.touched.push(0),
        }
    }

    /// Applies `ops` one by one, each journaled as it left the deck.
    fn apply(&mut self, label: &str, ops: Vec<DeckOp>, extend: bool) -> Vec<Vec<u8>> {
        let mut recs = Vec::with_capacity(ops.len());
        for (i, op) in ops.into_iter().enumerate() {
            self.note_touch(&op);
            let rec = {
                let probe = op.clone();
                if i == 0 && !extend {
                    self.history.run(&mut self.deck, label, vec![op]);
                } else {
                    self.history.extend_last(&mut self.deck, label, vec![op]);
                }
                native::encode_record(&self.deck, &probe)
            };
            recs.push(rec);
        }
        recs
    }

    /// Replays a journal record; false if it doesn't fit (a damaged journal).
    fn replay(&mut self, r: Record) -> bool {
        match r {
            Record::Run { label, ops } => self.replay_ops(&label, ops, false),
            Record::Extend { ops } => self.replay_ops("", ops, true),
            Record::Undo => {
                self.history.undo(&mut self.deck);
                self.generation += 1;
                self.touched.push(0);
                true
            }
            Record::Redo => {
                self.history.redo(&mut self.deck);
                self.generation += 1;
                self.touched.push(0);
                true
            }
            Record::Saved => true,
            Record::Media { id, mime, bytes } => {
                self.deck.put_media(id, &mime, &bytes);
                true
            }
        }
    }

    fn replay_ops(&mut self, label: &str, ops: Vec<Vec<u8>>, extend: bool) -> bool {
        for (i, b) in ops.iter().enumerate() {
            let Ok(op) = native::decode_record(&mut self.deck, b) else { return false };
            self.note_touch(&op);
            if i == 0 && !extend {
                self.history.run(&mut self.deck, label, vec![op]);
            } else {
                self.history.extend_last(&mut self.deck, label, vec![op]);
            }
        }
        true
    }

    /// Adds media to the deck (journaled, so a crash keeps it) and returns its
    /// id; the same bytes again give the same id.
    pub fn add_media(&mut self, mime: &str, bytes: &[u8]) -> Result<MediaId, String> {
        if !is_valid_media_len(bytes.len()) {
            return Err(format!("It is over {} MB, more than a slide takes.", MAX_MEDIA >> 20));
        }
        let before = self.deck.media_count();
        let id = self.deck.add_media(mime, bytes);
        if self.deck.media_count() != before {
            self.journal(&Record::Media { id, mime: mime.into(), bytes: bytes.to_vec() });
        }
        Ok(id)
    }

    /// Runs `ops` as one undo step: applied and journaled.
    pub fn run(&mut self, label: &str, ops: Vec<DeckOp>) {
        if ops.is_empty() {
            return;
        }
        self.typing = None;
        let recs = self.apply(label, ops, false);
        self.journal(&Record::Run { label: label.into(), ops: recs });
        self.dirty = true;
    }

    /// Runs `ops` as part of the last undo step when that is the same kind
    /// of typing (`label`) in the same frame, else as a new one: a run of
    /// typing undoes as one step.
    pub fn typing(&mut self, label: &str, slide: SlideId, shape: u32, ops: Vec<DeckOp>) {
        if ops.is_empty() {
            return;
        }
        let key = (label.to_string(), slide, shape);
        if self.typing.as_ref() != Some(&key) || !self.history.can_undo() {
            self.run(label, ops);
            self.typing = Some(key);
            return;
        }
        let recs = self.apply(label, ops, true);
        self.journal(&Record::Extend { ops: recs });
        self.dirty = true;
    }

    /// The next change starts a new undo step.
    pub fn break_typing(&mut self) {
        self.typing = None;
    }

    /// Applies an op outside undo (never journaled; for views that try an op
    /// and take it back).
    pub fn probe(&mut self, op: DeckOp) -> DeckOp {
        op.apply(&mut self.deck)
    }

    pub fn undo(&mut self) -> bool {
        if !self.history.can_undo() {
            return false;
        }
        self.typing = None;
        self.journal(&Record::Undo);
        self.replay(Record::Undo);
        self.dirty = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.history.can_redo() {
            return false;
        }
        self.typing = None;
        self.journal(&Record::Redo);
        self.replay(Record::Redo);
        self.dirty = true;
        true
    }

    pub fn write_native<W: Write>(&self, out: W) -> io::Result<W> {
        native::save(&self.deck, out)
    }

    pub fn saved(&mut self) -> io::Result<()> {
        self.dirty = false;
        self.journal(&Record::Saved);
        if let Some(a) = &mut self.autosave {
            a.sync()?;
        }
        Ok(())
    }

    pub fn close(mut self) -> io::Result<()> {
        match self.autosave.take() {
            Some(a) => a.remove(),
            None => Ok(()),
        }
    }

    /// The id of the slide on screen.
    pub fn current_id(&self) -> Option<SlideId> {
        self.deck.slide_ids().nth(self.current)
    }

    /// Takes the slides changed since the last call (0: all of them).
    pub fn take_touched(&mut self) -> Vec<SlideId> {
        std::mem::take(&mut self.touched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use officina_slides::model::*;
    use officina_slides::ops::{new_slide, Target};
    use officina_text::ops::{Fragment, TextOp};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("atrium-slides-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn content(d: &mut Deck) -> Vec<Slide> {
        (0..d.slide_count()).map(|i| d.slide(i).unwrap().clone()).collect()
    }

    #[test]
    fn a_crash_comes_back_with_its_undo_steps() {
        let dir = tmp("crash");
        let mut doc = Doc::new("Talk");
        doc.autosave_to(&dir).unwrap();
        let obj = doc.deck.layout_of_kind("obj").unwrap().id;
        let s = new_slide(&mut doc.deck, obj);
        let sid = s.id;
        doc.run("New Slide", vec![DeckOp::InsertSlide { at: 1, slide: Box::new(s) }]);
        let shape = doc.deck.slide(1).unwrap().shapes[0].id;
        for ch in ["H", "i", "!"] {
            let at = doc.deck.slide(1).unwrap().shapes[0].text().unwrap().doc.para(0).unwrap().text.len() as u32;
            doc.typing("Typing", sid, shape, vec![DeckOp::Text { target: Target::Slide(sid), shape, op: TextOp::Splice { block: 0, at, del: 0, ins: Fragment { text: ch.into(), runs: vec![(0, 0)] } } }]);
        }
        let id2 = doc.deck.new_id();
        doc.run("Rectangle", vec![DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 9, shape: Box::new(Shape::rect(id2, Rect::new(0, 0, 10, 10), Fill::Solid(Color::rgb(0xff0000)))) }]);
        doc.undo();
        // A picture: its bytes are journaled before the shape that shows it.
        let media = doc.add_media("image/png", b"not really a png, but bytes").unwrap();
        assert_eq!(doc.add_media("image/png", b"not really a png, but bytes").unwrap(), media);
        let pid = doc.deck.new_id();
        doc.run("Insert Picture", vec![DeckOp::InsertShape { target: Target::Slide(sid), group: None, at: 0, shape: Box::new(Shape::new(pid, Rect::new(0, 0, 10, 10), ShapeKind::Picture { media, crop: [0; 4], line: None })) }]);
        doc.autosave().unwrap().sync().unwrap();
        doc.autosave().unwrap().settle().unwrap();
        let want = content(&mut doc.deck);
        drop(doc); // a crash: the folder stays
        let (mut back, rec) = recover(&dir).unwrap();
        assert_eq!(rec.torn_bytes, 0);
        assert!(back.dirty);
        assert!(content(&mut back.deck) == want);
        assert_eq!(&back.deck.media_bytes(media).unwrap()[..], &b"not really a png, but bytes"[..]);
        assert_eq!(back.deck.slide(1).unwrap().shapes[1].text().unwrap().text(), "Hi!");
        // The undo steps came back too: undo and redo the picture, then undo
        // it and the typing (one step).
        assert!(back.undo());
        assert!(back.redo());
        assert_eq!(back.deck.slide(1).unwrap().shapes.len(), want[1].shapes.len());
        back.undo();
        back.undo();
        assert_eq!(back.deck.slide(1).unwrap().shapes[0].text().unwrap().text(), "");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_protected_deck_keeps_nothing_in_the_clear() {
        let dir = tmp("protected");
        let src_path = dir.with_extension("plain.oslides");
        let mut doc = Doc::new("Talk");
        let media = doc.deck.add_media("image/png", b"PICTURE-BYTES-PICTURE-BYTES");
        let pid = doc.deck.new_id();
        doc.deck.slide_mut(0).unwrap().shapes.push(Shape::new(pid, Rect::new(0, 0, 10, 10), ShapeKind::Picture { media, crop: [0; 4], line: None }));
        fs::write(&src_path, native::save_to_vec(&doc.deck)).unwrap();
        // Opened mapped from a plain file, then given a password.
        let mut doc = Doc::from_file("Talk.oslides", &File::open(&src_path).unwrap()).unwrap();
        doc.autosave_to(&dir).unwrap();
        doc.set_password(Some("pw")).unwrap();
        let obj = doc.deck.layout_of_kind("obj").unwrap().id;
        let s = new_slide(&mut doc.deck, obj);
        doc.run("New Slide", vec![DeckOp::InsertSlide { at: 1, slide: Box::new(s) }]);
        // Saved over the file it is mapped from: sealed, and the deck no
        // longer reads that file.
        let spool = doc.spool_path();
        let src = doc.spool(&spool).unwrap();
        crate::mapped::copy_file(&src, &mut OpenOptions::new().write(true).open(&src_path).unwrap()).unwrap();
        doc.saved_as(&spool).unwrap();
        assert_eq!(doc.deck.media_bytes(media).unwrap().as_ref(), b"PICTURE-BYTES-PICTURE-BYTES");
        let saved = fs::read(&src_path).unwrap();
        assert!(sealed::is_sealed(&saved));
        assert_eq!(sealed::unseal(&saved, "pw").unwrap().0.len(), native::save_to_vec(&doc.deck).len());
        let s = new_slide(&mut doc.deck, obj);
        doc.run("New Slide", vec![DeckOp::InsertSlide { at: 0, slide: Box::new(s) }]);
        doc.autosave().unwrap().settle().unwrap();
        doc.autosave().unwrap().sync().unwrap();
        for e in fs::read_dir(&dir).unwrap().flatten() {
            let b = fs::read(e.path()).unwrap();
            assert!(!b.windows(13).any(|w| w == b"PICTURE-BYTES"), "{:?}", e.path());
        }
        drop(doc);
        assert!(recovery_locked(&dir));
        assert_eq!(recover(&dir).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(recover_with(&dir, Some("PW")).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        let (back, rec) = recover_with(&dir, Some("pw")).unwrap();
        assert_eq!((rec.actions, back.deck.slide_count()), (1, 3));
        assert!(back.protection.is_some());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&src_path);
    }

    #[test]
    fn a_save_streams_and_becomes_the_base() {
        let dir = tmp("spool");
        let src_path = dir.with_extension("src.oslides");
        let mut doc = Doc::new("Talk");
        let obj = doc.deck.layout_of_kind("obj").unwrap().id;
        for _ in 0..5 {
            let s = new_slide(&mut doc.deck, obj);
            doc.deck.push_slide(s);
        }
        let media = doc.deck.add_media("image/png", &[9u8; 100_000]);
        let pid = doc.deck.new_id();
        doc.deck.slide_mut(0).unwrap().shapes.push(Shape::new(pid, Rect::new(0, 0, 10, 10), ShapeKind::Picture { media, crop: [0; 4], line: None }));
        fs::write(&src_path, native::save_to_vec(&doc.deck)).unwrap();
        // Opened mapped, as a picked file is.
        let mut doc = Doc::from_file("Talk.oslides", &File::open(&src_path).unwrap()).unwrap();
        assert_eq!(doc.deck.loaded_count(), 0);
        doc.autosave_to(&dir).unwrap();
        let s = new_slide(&mut doc.deck, obj);
        doc.run("New Slide", vec![DeckOp::InsertSlide { at: 1, slide: Box::new(s) }]);
        // Save over the file the deck is mapped from: spooled, then copied.
        let spool = doc.spool_path();
        let src = doc.spool(&spool).unwrap();
        crate::mapped::copy_file(&src, &mut OpenOptions::new().write(true).open(&src_path).unwrap()).unwrap();
        doc.saved_as(&spool).unwrap();
        assert!(!doc.dirty && !spool.exists(), "the spooled file is the base now");
        assert_eq!(doc.deck.slide_count(), 7);
        assert_eq!(doc.deck.media_bytes(media).unwrap().len(), 100_000);
        let saved = fs::read(&src_path).unwrap();
        assert_eq!(native::load(Arc::new(saved)).unwrap().slide_count(), 7);
        // An edit after the save, then a crash: the base is the saved deck.
        let s = new_slide(&mut doc.deck, obj);
        doc.run("New Slide", vec![DeckOp::InsertSlide { at: 0, slide: Box::new(s) }]);
        doc.autosave().unwrap().sync().unwrap();
        drop(doc);
        let (back, rec) = recover(&dir).unwrap();
        assert_eq!((rec.actions, back.deck.slide_count()), (1, 8));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&src_path);
    }
}

/// Whether slide media payload size stays within [`MAX_MEDIA`].
#[inline]
pub(crate) const fn is_valid_media_len(len: usize) -> bool {
    len <= MAX_MEDIA
}

/// Whether `tag` identifies a valid slides autosave journal [`Record`] variant (`1..=6`).
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) const fn is_valid_record_tag(tag: u8) -> bool {
    matches!(tag, 1..=6)
}

/// Clamps undo history depth to [`UNDO_LIMIT`].
#[inline]
#[cfg_attr(not(any(test, kani)), allow(dead_code))]
pub(crate) const fn clamp_undo_depth(depth: usize) -> usize {
    if depth <= UNDO_LIMIT { depth } else { UNDO_LIMIT }
}

#[cfg(test)]
mod w21_tests {
    use super::*;

    #[test]
    fn media_record_tag_and_undo_depth_checks() {
        assert!(is_valid_media_len(MAX_MEDIA));
        assert!(!is_valid_media_len(MAX_MEDIA + 1));
        assert!(!is_valid_record_tag(0));
        for tag in 1..=6 {
            assert!(is_valid_record_tag(tag));
        }
        assert!(!is_valid_record_tag(7));
        assert_eq!(clamp_undo_depth(UNDO_LIMIT + 50), UNDO_LIMIT);
        for rec in [Record::Undo, Record::Redo, Record::Saved] {
            let enc = rec.encode();
            assert!(is_valid_record_tag(enc[0]));
            assert!(Record::decode(&enc).is_ok());
        }
        assert!(Record::decode(&[0]).is_err());
        assert!(Record::decode(&[7]).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn verify_is_valid_media_len() {
        let len: usize = kani::any();
        assert_eq!(is_valid_media_len(len), len <= MAX_MEDIA);
    }

    #[kani::proof]
    fn verify_is_valid_record_tag() {
        let tag: u8 = kani::any();
        assert_eq!(is_valid_record_tag(tag), (1..=6).contains(&tag));
    }

    #[kani::proof]
    fn verify_clamp_undo_depth() {
        let depth: usize = kani::any();
        let clamped = clamp_undo_depth(depth);
        assert!(clamped <= UNDO_LIMIT);
        assert!(clamped <= depth);
    }
}
