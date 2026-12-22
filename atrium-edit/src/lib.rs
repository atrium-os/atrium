//! Text Editor (docs/spec/text-editor.md): plain text and Markdown, lighter
//! than Artifex. This part is the model: reading a file's bytes into text
//! and back, the documents open in a window, find and replace, and the
//! numbers in the status bar. The window is [`ui`]; it runs headless in the
//! tests.
//!
//! Files come only from the document channel (opened in Files) or the
//! system picker, as descriptors; the app never names a path. A file is
//! read up to [`MAX_FILE`] and must be UTF-8 text: anything else is refused
//! with words, never shown as garbage or changed by a save.

pub mod pick;
pub mod ui;

use std::fs::File;
use std::io;

use pergola::code::CodeBuffer;
use pergola::reactive::Mutable;
use pergola::widgets::code_grid::CodeView;

/// The largest file opened, in bytes.
pub const MAX_FILE: usize = 16 << 20;
/// The most documents open in one window.
pub const MAX_DOCS: usize = 16;
/// The longest find or replace text, in bytes.
pub const MAX_FIND: usize = 1024;
/// A file's own name is cut to this many bytes for the tab.
pub const MAX_NAME: usize = 255;

/// How a file's lines end, kept so a save writes them back the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Ending {
    #[default]
    Lf,
    CrLf,
}

impl Ending {
    pub fn name(self) -> &'static str {
        match self {
            Ending::Lf => "LF",
            Ending::CrLf => "CRLF",
        }
    }
}

/// Why a file can't be opened as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    TooLarge,
    /// A NUL byte: a binary file.
    Binary,
    /// Not UTF-8, at this byte.
    NotUtf8(usize),
    Read(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::TooLarge => write!(f, "it is larger than {} MB", MAX_FILE >> 20),
            LoadError::Binary => write!(f, "it isn't text (it has NUL bytes)"),
            LoadError::NotUtf8(at) => write!(f, "it isn't UTF-8 text (byte {at})"),
            LoadError::Read(e) => write!(f, "it couldn't be read: {e}"),
        }
    }
}

/// A file's bytes as text: its lines as `\n`, and what to write back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub text: String,
    pub ending: Ending,
    /// It began with a UTF-8 byte order mark.
    pub bom: bool,
    /// Its lines didn't all end the same way, so a save (in `ending`)
    /// changes some of them.
    pub mixed: bool,
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// `bytes` as text, or why not.
pub fn load(bytes: &[u8]) -> Result<Loaded, LoadError> {
    if bytes.len() > MAX_FILE {
        return Err(LoadError::TooLarge);
    }
    let (bom, body) = match bytes.strip_prefix(BOM) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    if body.contains(&0) {
        return Err(LoadError::Binary);
    }
    let text = std::str::from_utf8(body).map_err(|e| LoadError::NotUtf8(e.valid_up_to() + if bom { 3 } else { 0 }))?;
    // CRLF when most line ends are; a lone CR is kept as it is.
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count();
    let ending = if crlf > 0 && crlf * 2 >= lf { Ending::CrLf } else { Ending::Lf };
    let mixed = crlf > 0 && crlf < lf;
    let text = if ending == Ending::CrLf { text.replace("\r\n", "\n") } else { text.to_string() };
    Ok(Loaded { text, ending, bom, mixed })
}

/// The bytes a save writes for `text`.
pub fn bytes_of(text: &str, ending: Ending, bom: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + if bom { 3 } else { 0 });
    if bom {
        out.extend_from_slice(BOM);
    }
    match ending {
        Ending::Lf => out.extend_from_slice(text.as_bytes()),
        Ending::CrLf => {
            for (i, line) in text.split('\n').enumerate() {
                if i > 0 {
                    out.extend_from_slice(b"\r\n");
                }
                out.extend_from_slice(line.as_bytes());
            }
        }
    }
    out
}

/// Up to `cap` bytes of `file` from offset 0, leaving its offset alone.
pub fn read_from_start(file: &File, cap: usize) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    while out.len() < cap {
        let want = buf.len().min(cap - out.len());
        let n = match file.read_at(&mut buf[..want], out.len() as u64) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// A file read from its descriptor as text.
pub fn read_text(file: &File) -> Result<Loaded, LoadError> {
    let bytes = read_from_start(file, MAX_FILE + 1).map_err(|e| LoadError::Read(e.to_string()))?;
    load(&bytes)
}

/// How many bytes a save of `text` writes, without building them.
pub fn saved_len(text_len: usize, newlines: usize, ending: Ending, bom: bool) -> usize {
    text_len + if ending == Ending::CrLf { newlines } else { 0 } + if bom { BOM.len() } else { 0 }
}

/// Writes `bytes` over the whole of `file` and makes it last: the space
/// reserved first, so running out of it fails before any byte changes;
/// then the new bytes from offset 0, the length cut to them, and `fsync`.
/// The descriptor's offset is not used. A write error after that point
/// (an I/O error) can still leave the file torn: the save is in place.
pub fn write_over(file: &File, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    reserve(file, bytes.len())?;
    file.write_all_at(bytes, 0)?;
    file.set_len(bytes.len() as u64)?;
    file.sync_all()
}

/// Allocates `len` bytes of `file` from 0. A filesystem that can't
/// (`EINVAL`, `EOPNOTSUPP`) is not an error; no space is.
fn reserve(file: &File, len: usize) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let Ok(len) = libc::off_t::try_from(len) else {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    };
    if len == 0 {
        return Ok(());
    }
    // SAFETY: the descriptor is open for as long as `file` is borrowed, and
    // posix_fallocate reads nothing from memory.
    let e = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) };
    match e {
        0 | libc::EINVAL | libc::EOPNOTSUPP => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

/// When a file was last changed, to tell whether someone else wrote it
/// since it was opened or saved here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
}

pub fn stamp(file: &File) -> Option<Stamp> {
    let m = file.metadata().ok()?;
    Some(Stamp { len: m.len(), modified: m.modified().ok() })
}

/// A name fit for a tab and the title: control and bidi characters dropped, at most
/// [`MAX_NAME`] bytes, never empty.
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().filter(|c| !c.is_control() && !atrium_chrome::is_bidi_control(*c)) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.trim().is_empty() { "Untitled".into() } else { out }
}

/// Lines, words and characters, for the status bar.
pub fn counts(text: &str) -> (usize, usize, usize) {
    // As `wc -l` counts, plus a last line with no newline: the empty place
    // after a final newline is where the caret can go, not a line.
    let lines = text.matches('\n').count() + usize::from(!text.is_empty() && !text.ends_with('\n'));
    (lines, text.split_whitespace().count(), text.chars().count())
}

/// Whether a type is Markdown (its tab says so, and Save As keeps `.md`).
pub fn is_markdown(mime: &str, name: &str) -> bool {
    mime == "text/markdown" || name.to_ascii_lowercase().ends_with(".md") || name.to_ascii_lowercase().ends_with(".markdown")
}

/// One open document.
#[derive(Clone)]
pub struct Doc<F> {
    pub id: u64,
    pub name: String,
    pub mime: String,
    /// Where a save goes: the descriptor it came on, when it may be written
    /// in place; `None` for a new document or one opened to view, which
    /// Save first asks the picker where to put.
    pub file: Option<F>,
    pub ending: Ending,
    pub bom: bool,
    /// The file's lines didn't all end the same way (the status bar says so).
    pub mixed: bool,
    pub buffer: Mutable<CodeBuffer>,
    pub view: Mutable<CodeView>,
}

impl<F> Doc<F> {
    /// Read through a borrow: this runs every frame for every document,
    /// and a clone would copy the undo history too.
    pub fn is_dirty(&self) -> bool {
        self.buffer.read(|b| b.is_dirty())
    }

    pub fn text(&self) -> String {
        self.buffer.read(|b| b.to_string())
    }

    pub fn bytes(&self) -> Vec<u8> {
        bytes_of(&self.text(), self.ending, self.bom)
    }

    /// Changes the buffer in place.
    pub fn edit<R>(&self, f: impl FnOnce(&mut CodeBuffer) -> R) -> R {
        self.buffer.update(f)
    }
}

/// Why a document couldn't be opened alongside the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    TooMany,
}

/// The documents in a window, and which is shown.
pub struct Docs<F> {
    pub docs: Vec<Doc<F>>,
    pub current: usize,
    next_id: u64,
}

impl<F> Default for Docs<F> {
    fn default() -> Self {
        Docs { docs: Vec::new(), current: 0, next_id: 1 }
    }
}

impl<F> Docs<F> {
    /// A new, empty document, shown.
    pub fn new_doc(&mut self) -> Result<u64, OpenError> {
        let n = (1..).find(|n| {
            let name = if *n == 1 { "Untitled.txt".to_string() } else { format!("Untitled {n}.txt") };
            !self.docs.iter().any(|d| d.name == name)
        }).unwrap_or(1);
        let name = if n == 1 { "Untitled.txt".to_string() } else { format!("Untitled {n}.txt") };
        self.add(name, "text/plain".into(), None, Loaded { text: String::new(), ending: Ending::Lf, bom: false, mixed: false })
    }

    /// An opened file, shown. `file` is where Save writes (`None`: Save
    /// asks where).
    pub fn add(&mut self, name: String, mime: String, file: Option<F>, loaded: Loaded) -> Result<u64, OpenError> {
        if self.docs.len() >= MAX_DOCS {
            return Err(OpenError::TooMany);
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut b = CodeBuffer::new(&loaded.text);
        b.mark_saved();
        self.docs.push(Doc {
            id,
            name: clean_name(&name),
            mime,
            file,
            ending: loaded.ending,
            bom: loaded.bom,
            mixed: loaded.mixed,
            buffer: Mutable::new(b),
            view: Mutable::new(CodeView::default()),
        });
        self.current = self.docs.len() - 1;
        Ok(id)
    }

    pub fn current(&self) -> Option<&Doc<F>> {
        self.docs.get(self.current)
    }

    pub fn current_mut(&mut self) -> Option<&mut Doc<F>> {
        self.docs.get_mut(self.current)
    }

    pub fn by_id(&mut self, id: u64) -> Option<&mut Doc<F>> {
        self.docs.iter_mut().find(|d| d.id == id)
    }

    pub fn show(&mut self, i: usize) {
        if i < self.docs.len() {
            self.current = i;
        }
    }

    pub fn step(&mut self, forward: bool) {
        let n = self.docs.len();
        if n > 1 {
            self.current = if forward { (self.current + 1) % n } else { (self.current + n - 1) % n };
        }
    }

    /// Closes the shown document, whatever its state: asking first is the
    /// window's job.
    pub fn close_current(&mut self) -> Option<Doc<F>> {
        if self.docs.is_empty() {
            return None;
        }
        let d = self.docs.remove(self.current);
        self.current = self.current.min(self.docs.len().saturating_sub(1));
        Some(d)
    }

    pub fn dirty(&self) -> usize {
        self.docs.iter().filter(|d| d.is_dirty()).count()
    }
}

/// Find text bounded to [`MAX_FIND`] bytes, cut at a character.
pub fn bounded(s: &str) -> &str {
    if s.len() <= MAX_FIND {
        return s;
    }
    let mut end = MAX_FIND;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_in_and_out_unchanged() {
        for bytes in [&b"one\ntwo\n"[..], b"one\r\ntwo\r\n", b"\xEF\xBB\xBFbom\n", b"", b"no end", b"lone\rcr\n", "π ≈ 3.14\n".as_bytes()] {
            let l = load(bytes).unwrap();
            assert!(!l.text.contains("\r\n"));
            assert_eq!(bytes_of(&l.text, l.ending, l.bom), bytes, "{bytes:?}");
        }
        let l = load(b"a\r\nb\r\n").unwrap();
        assert_eq!((l.text.as_str(), l.ending), ("a\nb\n", Ending::CrLf));
        // Mostly LF with one CRLF stays LF and keeps that CR.
        let l = load(b"a\nb\nc\nd\r\n").unwrap();
        assert_eq!(l.ending, Ending::Lf);
        assert_eq!(bytes_of(&l.text, l.ending, l.bom), b"a\nb\nc\nd\r\n");
    }

    #[test]
    fn what_isnt_text_is_refused() {
        assert_eq!(load(b"ab\0cd"), Err(LoadError::Binary));
        assert_eq!(load(b"ok \xff no"), Err(LoadError::NotUtf8(3)));
        assert_eq!(load(b"\xEF\xBB\xBFok \xff"), Err(LoadError::NotUtf8(6)));
        assert_eq!(load(&vec![b'a'; MAX_FILE + 1]), Err(LoadError::TooLarge));
        assert!(load(&vec![b'a'; MAX_FILE]).is_ok());
    }

    #[test]
    fn a_save_writes_the_whole_file_from_its_start() {
        use std::io::{Seek, SeekFrom, Write};
        let path = std::env::temp_dir().join(format!("atrium-edit-save-{}", std::process::id()));
        std::fs::write(&path, b"a much longer old text\n").unwrap();
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"").unwrap();
        write_over(&f, b"short\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"short\n");
        // And it reads back from the start, whatever the offset.
        assert_eq!(read_text(&f).unwrap().text, "short\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn names_counts_and_bounds() {
        assert_eq!(clean_name("notes\n.txt"), "notes.txt");
        assert_eq!(clean_name("\u{1b}[31m"), "[31m");
        assert_eq!(clean_name(""), "Untitled");
        assert_eq!(clean_name(&"é".repeat(300)).len(), 254);
        assert_eq!(counts("one two\nthree"), (2, 3, 13));
        assert_eq!(counts(""), (0, 0, 0));
        assert_eq!(counts("Notes.\nSecond line.\n"), (2, 3, 20));
        assert_eq!(counts("\n"), (1, 0, 1));
        assert_eq!(bounded(&"é".repeat(600)).len(), 1024);
        assert!(is_markdown("text/plain", "README.MD"));
    }

    #[test]
    fn documents_are_bounded_and_named() {
        let mut d: Docs<()> = Docs::default();
        d.new_doc().unwrap();
        d.new_doc().unwrap();
        assert_eq!(d.docs[1].name, "Untitled 2.txt");
        assert_eq!(d.current, 1);
        for _ in 2..MAX_DOCS {
            d.new_doc().unwrap();
        }
        assert_eq!(d.new_doc(), Err(OpenError::TooMany));
        d.show(0);
        d.close_current();
        assert_eq!(d.docs.len(), MAX_DOCS - 1);
        d.new_doc().unwrap();
        assert!(d.docs.iter().any(|x| x.name == "Untitled.txt"), "a freed name is used again");
        d.step(false);
        assert_eq!(d.current, MAX_DOCS - 2);
    }

    #[test]
    fn dirty_follows_edits_and_saves() {
        let mut d: Docs<()> = Docs::default();
        d.add("a.txt".into(), "text/plain".into(), None, load(b"hi\n").unwrap()).unwrap();
        assert_eq!(d.dirty(), 0);
        d.docs[0].edit(|b| b.insert("x"));
        assert_eq!(d.dirty(), 1);
        d.docs[0].edit(|b| b.mark_saved());
        assert_eq!(d.dirty(), 0);
        assert_eq!(d.docs[0].bytes(), b"xhi\n");
    }
}
