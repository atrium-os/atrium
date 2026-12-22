//! The decoder (archive.md §5, §6): one archive per session, read only
//! through its descriptor with `pread`, every pass held to
//! [`out_budget`](crate::out_budget).
//!
//! Reading an entry's bytes runs on a thread of its own that walks the
//! archive in order and hands over [`CHUNK`]-sized pieces: a tarball can
//! only be read front to back, so asking for entries in rising order reads
//! it once; asking out of order starts a new walk.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;

use crate::tarwalk::{self, Walker};
use crate::{cut, out_budget, Answer, Ask, Entry, Format, Kind, CHUNK, MAX_ENTRIES, MAX_NAME_BYTES_TOTAL, PAGE, PAGE_NAME_BYTES, WIRE_NAME};

/// A session's state.
#[derive(Default)]
pub struct Decoder {
    open: Option<Opened>,
    /// Tests lower the budget to try it without gigabytes.
    budget: Option<u64>,
}

struct Opened {
    src: Source,
    /// The list, made by one pass at the first `List`.
    list: Option<(Vec<Entry>, Option<String>)>,
    reading: Option<Reading>,
}

#[derive(Clone)]
struct Source {
    file: Arc<File>,
    len: u64,
    format: Format,
    /// What one pass may decompress: the list's pass gets this much, and
    /// all reading together (every walk, restarts included) shares
    /// `reading` (review A0-L1).
    budget: u64,
    reading: Arc<AtomicU64>,
}

impl Decoder {
    /// A decoder whose passes may decompress at most `bytes` (tests).
    pub fn with_budget(bytes: u64) -> Decoder {
        Decoder { open: None, budget: Some(bytes) }
    }

    /// One call (the worker's handler).
    pub fn call(&mut self, ask: Ask, file: Option<File>) -> Result<Answer, String> {
        match ask {
            Ask::Open => {
                if self.open.is_some() {
                    return Err("this session already has an archive".into());
                }
                let file = file.ok_or("no archive came with the call")?;
                let len = file.metadata().map_err(|e| format!("reading the archive: {e}"))?.len();
                let file = Arc::new(file);
                let format = detect(&file, len)?;
                let budget = self.budget.unwrap_or_else(|| out_budget(len));
                let reading = Arc::new(AtomicU64::new(budget));
                self.open = Some(Opened { src: Source { file, len, format, budget, reading }, list: None, reading: None });
                Ok(Answer::Opened { format })
            }
            Ask::List { from } => {
                let o = self.open.as_mut().ok_or("no archive is open")?;
                if o.list.is_none() {
                    o.list = Some(list(&o.src));
                }
                let Some((all, stopped)) = o.list.as_ref() else { return Err("no list".into()) };
                let from = usize::try_from(from).map_err(|_| "past the list")?;
                if from > all.len() {
                    return Err("past the list".into());
                }
                let mut entries = Vec::new();
                let mut names = 0usize;
                for e in &all[from..] {
                    if entries.len() == PAGE || (names + e.name.len() > PAGE_NAME_BYTES && !entries.is_empty()) {
                        break;
                    }
                    names += e.name.len();
                    entries.push(e.clone());
                }
                let end = from + entries.len();
                let next = if end < all.len() { Some(u32::try_from(end).map_err(|_| "past the list")?) } else { None };
                Ok(Answer::Page { entries, next, stopped: if next.is_none() { stopped.clone() } else { None } })
            }
            Ask::Read { index, at } => {
                let o = self.open.as_mut().ok_or("no archive is open")?;
                read(o, index, at)
            }
        }
    }
}

// ── the descriptor, read by position ──

/// The archive read with `pread` from its own position, so the caller's
/// descriptor offset (shared with any dup of it) never matters.
struct At {
    file: Arc<File>,
    pos: u64,
    len: u64,
}

impl At {
    fn new(src: &Source) -> At {
        At { file: src.file.clone(), pos: 0, len: src.len }
    }
}

impl Read for At {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let n = self.file.read_at(buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for At {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        Ok(self.pos)
    }
}

/// Counts what comes out of a decompressor and fails past the pass's
/// budget (zip bombs, archive.md §5).
struct Budget<R> {
    inner: R,
    left: Arc<AtomicU64>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let n64 = n as u64;
        let ok = self.left.try_update(Ordering::Relaxed, Ordering::Relaxed, |l| l.checked_sub(n64)).is_ok();
        if !ok {
            return Err(io::Error::other(BOMB));
        }
        Ok(n)
    }
}

const BOMB: &str = "the archive unpacks to far more than its size (a zip bomb?)";

// ── what it is ──

fn detect(file: &File, len: u64) -> Result<Format, String> {
    let mut head = [0u8; 6];
    let n = file.read_at(&mut head, 0).map_err(|e| format!("reading the archive: {e}"))?;
    let head = &head[..n];
    let single = if head.starts_with(&[0x1f, 0x8b]) {
        Some(Format::Gz)
    } else if head.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0]) {
        Some(Format::Xz)
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Some(Format::Zst)
    } else if head.starts_with(b"BZh") {
        Some(Format::Bz2)
    } else {
        None
    };
    if let Some(f) = single {
        // A tarball inside? Look at the first header's magic.
        let src = Source { file: Arc::new(file.try_clone().map_err(|e| e.to_string())?), len, format: f, budget: 1 << 20, reading: Arc::new(AtomicU64::new(1 << 20)) };
        let mut r = decompressor(&src, Arc::new(AtomicU64::new(1 << 20))).map_err(|e| format!("reading the archive: {e}"))?;
        let mut block = vec![0u8; 512];
        let got = fill(&mut r, &mut block).unwrap_or(0);
        let tar = got == 512 && is_tar_header(&block);
        return Ok(match (f, tar) {
            (Format::Gz, true) => Format::TarGz,
            (Format::Xz, true) => Format::TarXz,
            (Format::Zst, true) => Format::TarZst,
            (Format::Bz2, true) => Format::TarBz2,
            (f, _) => f,
        });
    }
    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        return Ok(Format::Zip);
    }
    let mut block = [0u8; 512];
    if file.read_at(&mut block, 0).ok() == Some(512) && is_tar_header(&block) {
        return Ok(Format::Tar);
    }
    if head.starts_with(&[b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c]) {
        return Err("7z archives can't be opened yet".into());
    }
    if head.starts_with(b"Rar!") {
        return Err("Archive can't open RAR files".into());
    }
    // A zip with something before it (a self-extracting one): found by its
    // central directory at the end (review A0-L2).
    let src = Source { file: Arc::new(file.try_clone().map_err(|e| e.to_string())?), len, format: Format::Zip, budget: 0, reading: Arc::new(AtomicU64::new(0)) };
    if zip::ZipArchive::new(At::new(&src)).is_ok() {
        return Ok(Format::Zip);
    }
    Err("Archive can't tell what this is".into())
}

/// A ustar or GNU header whose checksum holds. (A v7 tar, with no magic,
/// is not told apart from other bytes: "can't tell what this is".)
fn is_tar_header(b: &[u8]) -> bool {
    let Ok(block) = <&[u8; 512]>::try_from(b.get(..512).unwrap_or(&[])) else { return false };
    block[257..262] == *b"ustar" && tarwalk::checksum_holds(block)
}

/// The decompressed stream of a tarball or lone file, from its start.
fn decompressor(src: &Source, left: Arc<AtomicU64>) -> io::Result<Box<dyn Read + Send>> {
    let raw = io::BufReader::new(At::new(src));
    let inner: Box<dyn Read + Send> = match src.format {
        Format::Tar => Box::new(raw),
        Format::Gz | Format::TarGz => Box::new(flate2::bufread::MultiGzDecoder::new(raw)),
        Format::Xz | Format::TarXz => Box::new(lzma_rust2::XzReader::new(raw, true)),
        Format::Zst | Format::TarZst => Box::new(ruzstd::decoding::StreamingDecoder::new(raw).map_err(io::Error::other)?),
        Format::Bz2 | Format::TarBz2 => Box::new(bzip2::bufread::MultiBzDecoder::new(raw)),
        Format::Zip => return Err(io::Error::other("a zip is not one stream")),
    };
    Ok(Box::new(Budget { inner, left }))
}

fn is_tar(f: Format) -> bool {
    matches!(f, Format::Tar | Format::TarGz | Format::TarXz | Format::TarZst | Format::TarBz2)
}

/// Read until `buf` is full or the stream ends; how much was read.
fn fill(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

// ── the list ──

/// The whole list, in one pass, and why it stopped early if it did. What
/// was read before damage is kept (archive.md §4).
fn list(src: &Source) -> (Vec<Entry>, Option<String>) {
    let mut out = Vec::new();
    let mut names = 0usize;
    let mut push = |out: &mut Vec<Entry>, e: Entry| -> Option<String> {
        if out.len() >= MAX_ENTRIES {
            return Some(format!("the archive has more than {MAX_ENTRIES} items; only those are shown"));
        }
        names += e.name.len();
        if names > MAX_NAME_BYTES_TOTAL {
            return Some("the archive's names are too long altogether; the rest aren't shown".into());
        }
        out.push(e);
        None
    };
    let stopped = match src.format {
        Format::Zip => list_zip(src, &mut out, &mut push),
        f if is_tar(f) => list_tar(src, &mut out, &mut push),
        _ => {
            let _ = push(&mut out, Entry { name: String::new(), kind: Kind::File, size: None, packed: Some(src.len), mode: 0o644, mtime: None, crc32: None, encrypted: false });
            None
        }
    };
    (out, stopped)
}

type Push<'a> = dyn FnMut(&mut Vec<Entry>, Entry) -> Option<String> + 'a;

fn list_zip(src: &Source, out: &mut Vec<Entry>, push: &mut Push<'_>) -> Option<String> {
    let mut z = match zip::ZipArchive::new(At::new(src)) {
        Ok(z) => z,
        Err(e) => return Some(damaged(0, &e.to_string())),
    };
    for i in 0..z.len() {
        let f = match z.by_index_raw(i) {
            Ok(f) => f,
            Err(e) => return Some(damaged(out.len(), &e.to_string())),
        };
        let kind = if f.is_dir() {
            Kind::Dir
        } else if f.is_symlink() {
            Kind::Link
        } else if f.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let mut name = f.name().map(std::borrow::Cow::into_owned).unwrap_or_else(|_| name_text(f.name_raw()));
        cut(&mut name, WIRE_NAME);
        let mtime = f.last_modified().map(|d| unix_time(i64::from(d.year()), d.month(), d.day(), d.hour(), d.minute(), d.second()));
        let e = Entry { name, kind, size: Some(f.size()), packed: Some(f.compressed_size()), mode: f.unix_mode().unwrap_or(if kind == Kind::Dir { 0o755 } else { 0o644 }), mtime, crc32: Some(f.crc32()), encrypted: f.encrypted() };
        if let Some(why) = push(out, e) {
            return Some(why);
        }
    }
    None
}

fn list_tar(src: &Source, out: &mut Vec<Entry>, push: &mut Push<'_>) -> Option<String> {
    let left = Arc::new(AtomicU64::new(src.budget));
    let r = match decompressor(src, left) {
        Ok(r) => r,
        Err(e) => return Some(damaged(0, &e.to_string())),
    };
    let mut w = Walker::new(r);
    loop {
        match w.next() {
            Ok(None) => return None,
            Ok(Some(h)) => {
                if let Some(why) = push(out, tar_entry(&h)) {
                    return Some(why);
                }
            }
            Err(e) => return Some(damaged(out.len(), &e.to_string())),
        }
    }
}

fn tar_entry(h: &tarwalk::Head) -> Entry {
    let kind = match h.kind {
        _ if h.sparse => Kind::Sparse,
        b'0' | 0 | b'7' => Kind::File,
        b'5' => Kind::Dir,
        b'1' | b'2' => Kind::Link,
        _ => Kind::Other,
    };
    let mut name = name_text(&h.name);
    cut(&mut name, WIRE_NAME);
    Entry { name, kind, size: Some(h.size), packed: None, mode: h.mode, mtime: h.mtime, crc32: None, encrypted: false }
}

/// A name's bytes as text (review A0-L4): UTF-8 as it is; any byte that
/// isn't, as `%XX`, so a Latin-1 or Shift-JIS name is shown and kept
/// readable rather than refused.
pub fn name_text(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len());
    for chunk in b.utf8_chunks() {
        s.push_str(chunk.valid());
        for x in chunk.invalid() {
            s.push_str(&format!("%{x:02X}"));
        }
    }
    s
}

fn damaged(after: usize, why: &str) -> String {
    let mut s = if why.contains(BOMB) {
        BOMB.to_string()
    } else if after == 0 {
        format!("The archive is damaged: {why}")
    } else {
        format!("The archive is damaged after {after} items; those can still be taken out ({why})")
    };
    cut(&mut s, 512);
    s
}

/// Seconds since 1970 for a zip's local date and time (taken as UTC).
fn unix_time(y: i64, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> i64 {
    // Days from civil, Howard Hinnant's algorithm.
    let (mo, d) = (i64::from(mo.clamp(1, 12)), i64::from(d.clamp(1, 31)));
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(s)
}

// ── reading ──

enum Item {
    Chunk(Vec<u8>, bool),
    Fail(String),
}

/// A walk in progress.
struct Reading {
    want: SyncSender<u32>,
    items: Receiver<Item>,
    index: u32,
    at: u64,
    ended: bool,
}

fn read(o: &mut Opened, index: u32, at: u64) -> Result<Answer, String> {
    match &o.reading {
        Some(r) if r.index == index && r.at == at && !r.ended => {}
        // The next entry on: zip can jump, a tarball only goes forward.
        Some(r) if at == 0 && r.ended && (o.src.format == Format::Zip || index > r.index) => {
            if r.want.send(index).is_err() {
                o.reading = Some(start(&o.src, index)?);
            }
        }
        _ => o.reading = Some(start(&o.src, index)?),
    }
    let r = o.reading.as_mut().ok_or("no walk")?;
    if r.index != index || r.ended {
        r.index = index;
        r.at = 0;
        r.ended = false;
    }
    // A walk starts each entry at 0: pass over what was already read.
    loop {
        let item = r.items.recv().map_err(|_| "the walk ended".to_string())?;
        match item {
            Item::Fail(why) => {
                o.reading = None;
                return Err(why);
            }
            Item::Chunk(data, end) => {
                let skip = usize::try_from(at.saturating_sub(r.at)).unwrap_or(usize::MAX).min(data.len());
                r.at += data.len() as u64;
                r.ended = end;
                if skip == data.len() && !end {
                    continue;
                }
                return Ok(Answer::Bytes { data: data[skip..].to_vec(), end });
            }
        }
    }
}

/// A new walk, already asked for entry `index`.
fn start(src: &Source, index: u32) -> Result<Reading, String> {
    let (want, wants) = mpsc::sync_channel::<u32>(1);
    let (put, items) = mpsc::sync_channel::<Item>(1);
    let src = src.clone();
    std::thread::Builder::new()
        .name("archive-walk".into())
        .spawn(move || walk(src, wants, put))
        .map_err(|e| format!("starting a walk: {e}"))?;
    want.send(index).map_err(|_| "the walk ended".to_string())?;
    Ok(Reading { want, items, index, at: 0, ended: false })
}

/// The walk: for each entry asked for (rising, for a tarball), its bytes
/// in chunks. Ends when the session drops its side.
fn walk(src: Source, wants: Receiver<u32>, put: SyncSender<Item>) {
    let left = src.reading.clone();
    let fail = |put: &SyncSender<Item>, why: String| {
        let _ = put.send(Item::Fail(why));
    };
    if src.format == Format::Zip {
        let mut z = match zip::ZipArchive::new(At::new(&src)) {
            Ok(z) => z,
            Err(e) => return fail(&put, format!("The archive is damaged: {e}")),
        };
        while let Ok(i) = wants.recv() {
            let Ok(i) = usize::try_from(i) else { return fail(&put, "no such item".into()) };
            let f = match z.by_index(i) {
                Ok(f) => f,
                Err(zip::result::ZipError::UnsupportedArchive(w)) if w.contains("assword") => return fail(&put, "this item needs a password (not yet supported)".into()),
                Err(e) => return fail(&put, format!("this item can't be read: {e}")),
            };
            let size = f.size();
            let mut r = Budget { inner: f, left: left.clone() };
            if !send_entry(&mut r, Some(size), &put) {
                return;
            }
        }
        return;
    }
    let r = match decompressor(&src, left) {
        Ok(r) => r,
        Err(e) => return fail(&put, format!("The archive is damaged: {e}")),
    };
    if !is_tar(src.format) {
        // A lone compressed file: entry 0, once.
        let mut r = r;
        while let Ok(i) = wants.recv() {
            if i != 0 {
                return fail(&put, "no such item".into());
            }
            if !send_entry(&mut r, None, &put) {
                return;
            }
        }
        return;
    }
    let mut w = Walker::new(r);
    let mut next = 0u32;
    while let Ok(i) = wants.recv() {
        if i < next {
            return fail(&put, "that item was passed already".into());
        }
        let size = loop {
            match w.next() {
                Ok(None) => return fail(&put, "no such item".into()),
                Err(e) => return fail(&put, damaged(next as usize, &e.to_string())),
                Ok(Some(h)) => {
                    next += 1;
                    if next - 1 == i {
                        break h.size;
                    }
                }
            }
        };
        if !send_entry(&mut w.data(), Some(size), &put) {
            return;
        }
    }
}

/// One entry's bytes, in chunks; never more than `size` declared. False
/// when the walk should end (the session left, or it failed).
fn send_entry(r: &mut dyn Read, size: Option<u64>, put: &SyncSender<Item>) -> bool {
    let mut sent = 0u64;
    loop {
        let mut buf = vec![0u8; CHUNK];
        let n = match fill(r, &mut buf) {
            Ok(n) => n,
            Err(e) => {
                let why = if e.to_string().contains(BOMB) { BOMB.to_string() } else { format!("this item is damaged: {e}") };
                let _ = put.send(Item::Fail(why));
                return false;
            }
        };
        buf.truncate(n);
        sent += n as u64;
        let end = n < CHUNK;
        if size.is_some_and(|s| sent > s) {
            let _ = put.send(Item::Fail("this item is longer than the archive says".into()));
            return false;
        }
        if end && size.is_some_and(|s| sent < s) {
            let _ = put.send(Item::Fail("this item is cut short".into()));
            return false;
        }
        if put.send(Item::Chunk(buf, end)).is_err() {
            return false;
        }
        if end {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_dates_become_unix_time() {
        assert_eq!(unix_time(1980, 1, 1, 0, 0, 0), 315_532_800);
        assert_eq!(unix_time(2026, 12, 22, 7, 30, 0), 1_797_924_600);
    }
}
