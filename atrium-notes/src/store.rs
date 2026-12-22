//! Where the notes are kept (notes.md §3): one file per note in the app's
//! own data, `<dir>/<id>.md`, Recently deleted in `<dir>/deleted/`, and one
//! index of what the files don't say (created, changed, pinned, deleted).
//!
//! Every write is a fresh `O_EXCL` temporary in the same directory, written,
//! `fsync`ed, renamed over the old file and the directory `fsync`ed: a
//! crash leaves the old note or the new one, never half of either. A
//! malformed index costs only the pins: the notes are found again from
//! their files. A file that isn't a note this store could have written
//! (too big, not UTF-8, a NUL) is kept and listed as unreadable, never
//! dropped. Only regular `<32 hex>.md` files are read, never through a
//! link.
//!
//! One writer at a time: [`Store::open`] holds `flock` on `<dir>/.lock`
//! for as long as the store lives; a second opener (the window and the
//! `notes` command in Notes' console) gets the store read-only.
//!
//! "Removed" means removed from Notes: Tessera keeps snapshots of the
//! app's data for a while (notes.md §3), so this is not erasure.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The most notes, and the most in Recently deleted.
pub const MAX_NOTES: usize = 4096;
/// The longest note, in bytes.
pub const MAX_NOTE: usize = 1 << 20;
/// All notes together, Recently deleted included, in bytes.
pub const MAX_ALL: usize = 64 << 20;
/// How long Recently deleted keeps a note, seconds.
pub const KEEP_DELETED: u64 = 30 * 86_400;
/// The longest title shown, in characters.
pub const TITLE_CHARS: usize = 80;

const INDEX: &str = "index";
const DELETED: &str = "deleted";
const TEMP: &str = ".tmp-";
const MAGIC: &[u8; 4] = b"ANX1";
const ENTRY: usize = 16 + 8 + 8 + 1 + 8;

pub type Id = [u8; 16];

/// What the list shows of a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub id: Id,
    pub created: u64,
    pub changed: u64,
    pub pinned: bool,
    /// When it went to Recently deleted.
    pub deleted: Option<u64>,
    pub bytes: usize,
    pub title: String,
    /// Why it can't be opened here, for a file found that this store
    /// wouldn't write.
    pub unreadable: Option<&'static str>,
}

/// Why something wasn't done, in words for the status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// A bound on the number of notes or their size in all.
    Full,
    /// A note over [`MAX_NOTE`].
    TooLong,
    NoSuchNote,
    NotText(&'static str),
    Io(String),
    /// Another Notes has the store; this one only reads.
    ReadOnly,
}

impl Refused {
    pub fn words(&self) -> String {
        match self {
            Refused::Full => "Notes is full: delete some notes, or empty Recently deleted".into(),
            Refused::TooLong => "A note can be at most 1 MiB".into(),
            Refused::NoSuchNote => "That note isn't here any more".into(),
            Refused::NotText(why) => format!("It isn't a note: {why}"),
            Refused::Io(e) => format!("Couldn't save: {e}"),
            Refused::ReadOnly => "Notes is open elsewhere, so this one only reads and may be out of date".into(),
        }
    }
}

impl From<io::Error> for Refused {
    fn from(e: io::Error) -> Refused {
        Refused::Io(e.to_string())
    }
}

/// `bytes` as a note's text: at most [`MAX_NOTE`], no NUL, UTF-8.
pub fn check_text(b: &[u8]) -> Result<&str, &'static str> {
    if b.len() > MAX_NOTE {
        return Err("it is over 1 MiB");
    }
    if b.contains(&0) {
        return Err("it isn't text");
    }
    std::str::from_utf8(b).map_err(|_| "it isn't UTF-8 text")
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A note's title: its first line with words, without Markdown's marks at
/// the start, control or bidi characters, cut at [`TITLE_CHARS`].
pub fn title(text: &str) -> String {
    for line in text.lines() {
        let mut l = line.trim_start();
        loop {
            let before = l;
            for mark in ["- [ ]", "- [x]", "- [X]", "#", "-", "*", "+", ">"] {
                l = l.strip_prefix(mark).unwrap_or(l).trim_start();
            }
            if l == before {
                break;
            }
        }
        let t: String = l.chars().filter(|&c| !c.is_control() && !is_bidi_control(c)).collect();
        let t = t.trim();
        if !t.is_empty() {
            return t.chars().take(TITLE_CHARS).collect();
        }
    }
    String::new()
}

pub fn hex(id: &Id) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// A note's id from its file name, `<32 lowercase hex>.md`.
pub fn id_of(name: &str) -> Option<Id> {
    let h = name.strip_suffix(".md")?.as_bytes();
    if h.len() != 32 || !h.iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c)) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, o) in id.iter_mut().enumerate() {
        let n = |c: u8| if c.is_ascii_digit() { c - b'0' } else { c - b'a' + 10 };
        *o = (n(h[2 * i]) << 4) | n(h[2 * i + 1]);
    }
    Some(id)
}

fn random() -> io::Result<Id> {
    let mut id = [0u8; 16];
    // SAFETY: getrandom writes at most `id.len()` bytes into a live buffer.
    let n = unsafe { libc::getrandom(id.as_mut_ptr().cast(), id.len(), 0) };
    if usize::try_from(n).ok() != Some(id.len()) {
        return Err(io::Error::last_os_error());
    }
    Ok(id)
}

/// Write `bytes` as `dir/name`, whole or not at all.
fn atomic_write(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{TEMP}{}", hex(&random()?)));
    let done = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, dir.join(name))
    })();
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done?;
    File::open(dir)?.sync_all()
}

/// Set a file's change time to now: a note's time in Recently deleted,
/// which a rebuilt index reads back from it.
fn touch(p: &Path) -> io::Result<()> {
    let f = OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    // SAFETY: a null `times` sets both times to now on a live descriptor.
    if unsafe { libc::futimens(std::os::fd::AsRawFd::as_raw_fd(&f), std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    f.sync_all()
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// The index: per id, (created, changed, pinned, deleted at).
type Index = BTreeMap<Id, (u64, u64, bool, Option<u64>)>;

fn read_index(b: &[u8]) -> Option<Index> {
    let rest = b.strip_prefix(MAGIC)?;
    let n = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
    let rows = rest.get(4..)?;
    if n > 2 * MAX_NOTES || rows.len() != n.checked_mul(ENTRY)? {
        return None;
    }
    let mut out = Index::new();
    for r in rows.chunks_exact(ENTRY) {
        let id: Id = r[..16].try_into().ok()?;
        let u = |a: usize| r.get(a..a + 8).and_then(|s| s.try_into().ok()).map(u64::from_le_bytes);
        let (created, changed, flags, at) = (u(16)?, u(24)?, r[32], u(33)?);
        if flags & !3 != 0 || out.insert(id, (created, changed, flags & 1 != 0, (flags & 2 != 0).then_some(at))).is_some() {
            return None;
        }
    }
    Some(out)
}

fn write_index(notes: &BTreeMap<Id, Meta>) -> Vec<u8> {
    let mut b = MAGIC.to_vec();
    // At most 2 * MAX_NOTES notes are kept, well inside a u32.
    b.extend_from_slice(&(notes.len() as u32).to_le_bytes());
    for m in notes.values() {
        b.extend_from_slice(&m.id);
        b.extend_from_slice(&m.created.to_le_bytes());
        b.extend_from_slice(&m.changed.to_le_bytes());
        b.push(u8::from(m.pinned) | (u8::from(m.deleted.is_some()) << 1));
        b.extend_from_slice(&m.deleted.unwrap_or(0).to_le_bytes());
    }
    b
}

pub struct Store {
    dir: PathBuf,
    notes: BTreeMap<Id, Meta>,
    /// The index was malformed or missing when opened: pins were lost.
    pub rebuilt: bool,
    /// The lock, held while the store lives; `None`: read-only.
    lock: Option<File>,
}

impl Store {
    /// Open (or make) the store in `dir`, find every note, and let go of
    /// what Recently deleted has kept for 30 days.
    pub fn open(dir: &Path, now: u64) -> io::Result<Store> {
        for d in [dir.to_path_buf(), dir.join(DELETED)] {
            fs::create_dir_all(&d)?;
            fs::set_permissions(&d, fs::Permissions::from_mode(0o700))?;
        }
        let lf = OpenOptions::new().read(true).write(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(dir.join(".lock"))?;
        // SAFETY: flock on a live descriptor we own.
        let lock = if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lf), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            Some(lf)
        } else {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::WouldBlock {
                return Err(e);
            }
            None
        };
        let index = fs::read(dir.join(INDEX)).ok().and_then(|b| read_index(&b));
        let rebuilt = index.is_none();
        let index = index.unwrap_or_default();
        let mut notes = BTreeMap::new();
        // Bounded: at most this many notes found, and this many bytes read.
        let (mut seen, mut read) = (0usize, 0usize);
        for (sub, deleted) in [(dir.to_path_buf(), false), (dir.join(DELETED), true)] {
            for e in fs::read_dir(&sub)?.flatten() {
                if seen >= 2 * MAX_NOTES {
                    break;
                }
                let name = e.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.starts_with(TEMP) {
                    // A write that never finished: the note is the old file.
                    if lock.is_some() {
                        let _ = fs::remove_file(e.path());
                    }
                    continue;
                }
                let Some(id) = id_of(name) else { continue };
                let Ok(md) = e.metadata() else { continue };
                if !md.is_file() || notes.contains_key(&id) {
                    continue;
                }
                seen += 1;
                let mtime = u64::try_from(md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())).unwrap_or(0);
                let (created, changed, pinned, at) = index.get(&id).copied().unwrap_or((mtime, mtime, false, None));
                let mut m = Meta { id, created, changed, pinned, deleted: deleted.then(|| at.unwrap_or(mtime)), bytes: 0, title: String::new(), unreadable: None };
                let size = usize::try_from(md.len()).unwrap_or(usize::MAX);
                if size > MAX_NOTE {
                    m.bytes = size;
                    m.unreadable = Some("it is over 1 MiB");
                } else if read.saturating_add(size) > MAX_ALL {
                    m.bytes = size;
                    m.unreadable = Some("Notes holds more than 64 MiB");
                } else {
                    match read_bounded(&e.path()) {
                        Ok(b) => {
                            read += b.len();
                            m.bytes = b.len();
                            match check_text(&b) {
                                Ok(t) => m.title = title(t),
                                Err(why) => m.unreadable = Some(why),
                            }
                        }
                        Err(_) => {
                            m.bytes = size;
                            m.unreadable = Some("it couldn't be read");
                        }
                    }
                }
                notes.insert(id, m);
            }
        }
        let mut s = Store { dir: dir.into(), notes, rebuilt, lock };
        if s.lock.is_some() {
            s.purge(now).map_err(|e| io::Error::other(e.words()))?;
            s.save_index()?;
        }
        Ok(s)
    }

    /// Whether this one only reads (another Notes has the lock).
    pub fn read_only(&self) -> bool {
        self.lock.is_none()
    }

    fn writable(&self) -> Result<(), Refused> {
        if self.lock.is_none() { Err(Refused::ReadOnly) } else { Ok(()) }
    }

    /// Whether Recently deleted is full: one more delete removes its oldest.
    pub fn deleted_full(&self) -> bool {
        self.count(true) >= MAX_NOTES
    }

    fn save_index(&self) -> io::Result<()> {
        atomic_write(&self.dir, INDEX, &write_index(&self.notes))
    }

    fn path(&self, m: &Meta) -> PathBuf {
        let name = format!("{}.md", hex(&m.id));
        if m.deleted.is_some() { self.dir.join(DELETED).join(name) } else { self.dir.join(name) }
    }

    /// Notes or Recently deleted: pinned first, then the latest change.
    pub fn list(&self, deleted: bool) -> Vec<&Meta> {
        let mut v: Vec<&Meta> = self.notes.values().filter(|m| m.deleted.is_some() == deleted).collect();
        v.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.changed.cmp(&a.changed)).then(a.id.cmp(&b.id)));
        v
    }

    pub fn get(&self, id: &Id) -> Option<&Meta> {
        self.notes.get(id)
    }

    /// All notes' bytes together.
    pub fn total(&self) -> usize {
        self.notes.values().map(|m| m.bytes).sum()
    }

    fn count(&self, deleted: bool) -> usize {
        self.notes.values().filter(|m| m.deleted.is_some() == deleted).count()
    }

    /// A note's text.
    pub fn read(&self, id: &Id) -> Result<String, Refused> {
        let m = self.notes.get(id).ok_or(Refused::NoSuchNote)?;
        if let Some(why) = m.unreadable {
            return Err(Refused::NotText(why));
        }
        let b = read_bounded(&self.path(m))?;
        check_text(&b).map(str::to_string).map_err(Refused::NotText)
    }

    /// A note's bytes as they are, for Export (an unreadable one too).
    pub fn bytes(&self, id: &Id) -> Result<Vec<u8>, Refused> {
        let m = self.notes.get(id).ok_or(Refused::NoSuchNote)?;
        let mut b = Vec::new();
        open_note(&self.path(m))?.take(MAX_ALL as u64).read_to_end(&mut b)?;
        Ok(b)
    }

    /// A new note with `text` (empty for New, a file's for Import).
    pub fn create(&mut self, text: &str, now: u64) -> Result<Id, Refused> {
        self.writable()?;
        if text.len() > MAX_NOTE {
            return Err(Refused::TooLong);
        }
        if self.count(false) >= MAX_NOTES || self.total().saturating_add(text.len()) > MAX_ALL {
            return Err(Refused::Full);
        }
        let id = random()?;
        if self.notes.contains_key(&id) {
            return Err(Refused::Io("an id came up twice".into()));
        }
        let m = Meta { id, created: now, changed: now, pinned: false, deleted: None, bytes: text.len(), title: title(text), unreadable: None };
        atomic_write(&self.dir, &format!("{}.md", hex(&id)), text.as_bytes())?;
        self.notes.insert(id, m);
        self.save_index()?;
        Ok(id)
    }

    /// Save a note's text. Refused, with nothing written, past the bounds.
    pub fn write(&mut self, id: &Id, text: &str, now: u64) -> Result<(), Refused> {
        self.writable()?;
        let m = self.notes.get(id).ok_or(Refused::NoSuchNote)?;
        if m.deleted.is_some() || m.unreadable.is_some() {
            return Err(Refused::NoSuchNote);
        }
        if text.len() > MAX_NOTE {
            return Err(Refused::TooLong);
        }
        if (self.total() - m.bytes).saturating_add(text.len()) > MAX_ALL {
            return Err(Refused::Full);
        }
        atomic_write(&self.dir, &format!("{}.md", hex(id)), text.as_bytes())?;
        if let Some(m) = self.notes.get_mut(id) {
            m.bytes = text.len();
            m.title = title(text);
            m.changed = now;
        }
        self.save_index()?;
        Ok(())
    }

    pub fn pin(&mut self, id: &Id, on: bool) -> Result<(), Refused> {
        self.writable()?;
        let m = self.notes.get_mut(id).filter(|m| m.deleted.is_none()).ok_or(Refused::NoSuchNote)?;
        m.pinned = on;
        self.save_index()?;
        Ok(())
    }

    /// To Recently deleted. When it is full the oldest there goes for good.
    pub fn delete(&mut self, id: &Id, now: u64) -> Result<(), Refused> {
        self.writable()?;
        let m = self.notes.get(id).filter(|m| m.deleted.is_none()).ok_or(Refused::NoSuchNote)?.clone();
        while self.count(true) >= MAX_NOTES {
            let oldest = self.list(true).into_iter().min_by_key(|m| (m.deleted, m.id)).map(|m| m.id);
            match oldest {
                Some(o) => self.erase(&o)?,
                None => break,
            }
        }
        let from = self.path(&m);
        let to = self.dir.join(DELETED).join(format!("{}.md", hex(id)));
        // The time first, on disk, then the move: a crash between them and a
        // lost index still find it deleted now, not when last changed.
        touch(&from)?;
        fs::rename(&from, &to)?;
        sync_dir(&self.dir)?;
        sync_dir(&self.dir.join(DELETED))?;
        if let Some(m) = self.notes.get_mut(id) {
            m.deleted = Some(now);
            m.pinned = false;
        }
        self.save_index()?;
        Ok(())
    }

    /// Back from Recently deleted.
    pub fn restore(&mut self, id: &Id) -> Result<(), Refused> {
        self.writable()?;
        let m = self.notes.get(id).filter(|m| m.deleted.is_some()).ok_or(Refused::NoSuchNote)?.clone();
        if self.count(false) >= MAX_NOTES {
            return Err(Refused::Full);
        }
        fs::rename(self.path(&m), self.dir.join(format!("{}.md", hex(id))))?;
        sync_dir(&self.dir.join(DELETED))?;
        sync_dir(&self.dir)?;
        if let Some(m) = self.notes.get_mut(id) {
            m.deleted = None;
        }
        self.save_index()?;
        Ok(())
    }

    fn erase(&mut self, id: &Id) -> Result<(), Refused> {
        let m = self.notes.get(id).ok_or(Refused::NoSuchNote)?;
        match fs::remove_file(self.path(m)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.notes.remove(id);
        Ok(())
    }

    /// Let go of what Recently deleted kept for [`KEEP_DELETED`]; how many.
    pub fn purge(&mut self, now: u64) -> Result<usize, Refused> {
        self.writable()?;
        let old: Vec<Id> = self.notes.values().filter(|m| m.deleted.is_some_and(|at| now.saturating_sub(at) >= KEEP_DELETED)).map(|m| m.id).collect();
        for id in &old {
            self.erase(id)?;
        }
        if !old.is_empty() {
            sync_dir(&self.dir.join(DELETED))?;
            self.save_index()?;
        }
        Ok(old.len())
    }

    /// Empty Recently deleted (after the person's yes); how many.
    pub fn empty_deleted(&mut self) -> Result<usize, Refused> {
        self.writable()?;
        let all: Vec<Id> = self.list(true).iter().map(|m| m.id).collect();
        for id in &all {
            self.erase(id)?;
        }
        sync_dir(&self.dir.join(DELETED))?;
        self.save_index()?;
        Ok(all.len())
    }
}

/// A note's file: never through a link, never anything but a regular
/// file (a FIFO put in its place can't hang the read).
fn open_note(p: &Path) -> io::Result<File> {
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(f)
}

fn read_bounded(p: &Path) -> io::Result<Vec<u8>> {
    let mut b = Vec::new();
    open_note(p)?.take(MAX_NOTE as u64 + 1).read_to_end(&mut b)?;
    Ok(b)
}
