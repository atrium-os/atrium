//! Taking entries out (archive.md §4 Extract, §5, §16): every name checked
//! again, every file and folder made under one new folder through a
//! [`Maker`], one level at a time, each file written as a hidden part file
//! and given its name only when its size and CRC hold. The picker's new
//! folder is filled by the picker itself (the app may not write in the
//! person's folders), so the window passes its own `Maker`; [`Local`]
//! makes them with `openat`/`mkdirat` and `O_NOFOLLOW` in a folder the app
//! holds.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use atrium_archive_decode::names::{self, MAX_PART};
use atrium_archive_decode::{out_budget, Entry, Format, Kind};
use rustix::fs::{self as at, Mode, OFlags, Timespec, Timestamps};
use rustix::io::Errno;

/// What reads an entry's bytes: the decoder's session, or a test's.
pub trait Source {
    /// Entry `index`'s bytes from `at`, and whether they are the last.
    fn read(&mut self, index: u32, at: u64) -> Result<(Vec<u8>, bool), String>;
}

/// Why a [`Maker`] step didn't happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// The name is already there: try the next number.
    Taken,
    Failed(String),
}

/// What makes the folders and files: `at` is a made folder's parts from
/// the new folder (empty: the new folder itself), each name one part.
pub trait Maker {
    /// Make folder `name` in `at`.
    fn folder(&mut self, at: &[String], name: &str) -> Result<(), Refused>;
    /// Make the empty hidden part file `part` in `at`, open to write;
    /// `exec`: a program.
    fn part(&mut self, at: &[String], part: &str, exec: bool) -> Result<OwnedFd, Refused>;
    /// Give the finished `part` the name `name`, never replacing anything,
    /// and remove the part. On `Taken` the part stays, for the next name.
    fn place(&mut self, at: &[String], part: &str, name: &str) -> Result<(), Refused>;
    /// Remove the unfinished `part`.
    fn discard(&mut self, at: &[String], part: &str);
    /// Bytes free on the disk and the disk's size; None when they can't
    /// be read (the job is then refused: no bound, no extract).
    fn space(&self) -> Option<(u64, u64)>;
}

/// A [`Maker`] in a folder this process holds (a stick's folder, a test's).
pub struct Local {
    root: OwnedFd,
    /// The last folder opened, kept for the next file in it.
    open: Option<(Vec<String>, OwnedFd)>,
}

impl Local {
    pub fn new(root: OwnedFd) -> Local {
        Local { root, open: None }
    }

    /// An open descriptor for made folder `made`, walked from the root one
    /// level at a time, never through a link.
    fn dir(&mut self, made: &[String]) -> Result<OwnedFd, Refused> {
        if let Some((p, fd)) = &self.open {
            if p == made {
                return fd.try_clone().map_err(|e| Refused::Failed(e.to_string()));
            }
        }
        let mut fd = self.root.try_clone().map_err(|e| Refused::Failed(e.to_string()))?;
        for part in made {
            fd = open_dir(fd.as_fd(), part).map_err(Refused::Failed)?;
        }
        self.open = Some((made.to_vec(), fd.try_clone().map_err(|e| Refused::Failed(e.to_string()))?));
        Ok(fd)
    }
}

impl Maker for Local {
    fn folder(&mut self, at: &[String], name: &str) -> Result<(), Refused> {
        let dir = self.dir(at)?;
        match at::mkdirat(&dir, name, Mode::from_raw_mode(0o755)) {
            Ok(()) => Ok(()),
            Err(Errno::EXIST) => Err(Refused::Taken),
            Err(e) => Err(Refused::Failed(words(e))),
        }
    }

    fn part(&mut self, at: &[String], part: &str, exec: bool) -> Result<OwnedFd, Refused> {
        let dir = self.dir(at)?;
        // The final mode now: no fchmod later (review A3-L1).
        let mode = if exec { 0o755 } else { 0o644 };
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        match at::openat(&dir, part, flags, Mode::from_raw_mode(mode)) {
            Ok(fd) => Ok(fd),
            Err(Errno::EXIST) => Err(Refused::Taken),
            Err(e) => Err(Refused::Failed(words(e))),
        }
    }

    /// `linkat` (which never replaces), then the part goes. Where the disk
    /// refuses hard links, an `O_EXCL` placeholder holds the name and the
    /// part is renamed over it.
    fn place(&mut self, at: &[String], part: &str, name: &str) -> Result<(), Refused> {
        let dir = self.dir(at)?;
        match at::linkat(&dir, part, &dir, name, at::AtFlags::empty()) {
            Ok(()) => {
                let _ = at::unlinkat(&dir, part, at::AtFlags::empty());
                Ok(())
            }
            Err(Errno::EXIST) => Err(Refused::Taken),
            Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK | Errno::NOSYS) => {
                match at::openat(&dir, name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600)) {
                    Ok(_) => {}
                    Err(Errno::EXIST) => return Err(Refused::Taken),
                    Err(x) => return Err(Refused::Failed(words(x))),
                }
                at::renameat(&dir, part, &dir, name).map_err(|x| {
                    let _ = at::unlinkat(&dir, name, at::AtFlags::empty());
                    Refused::Failed(words(x))
                })
            }
            Err(x) => Err(Refused::Failed(words(x))),
        }
    }

    fn discard(&mut self, at: &[String], part: &str) {
        if let Ok(dir) = self.dir(at) {
            let _ = at::unlinkat(&dir, part, at::AtFlags::empty());
        }
    }

    fn space(&self) -> Option<(u64, u64)> {
        space_of(self.root.as_fd())
    }
}

/// The most a disk keeps free after extracting ([`kept_free`]).
pub const KEEP_FREE: u64 = 1 << 30;
/// The least it keeps (unless the job's own bound is lower).
pub const KEEP_FREE_MIN: u64 = 64 << 20;

/// What a disk of `size` bytes keeps free: a twentieth of it, at least
/// [`KEEP_FREE_MIN`], at most `most` (the job's `keep_free`). It depends on
/// the disk, never on what is free now, so jobs one after another never
/// take the disk below it.
pub fn kept_free(size: u64, most: u64) -> u64 {
    (size / 20).max(KEEP_FREE_MIN).min(most)
}

/// The disk's free bytes and size.
pub fn space_of(fd: BorrowedFd<'_>) -> Option<(u64, u64)> {
    at::fstatvfs(fd).ok().map(|v| (v.f_bavail.saturating_mul(v.f_frsize), v.f_blocks.saturating_mul(v.f_frsize)))
}

/// What may be written, and the words when the disk can't take more.
fn room(space: Option<(u64, u64)>, most: u64) -> Result<(u64, String), String> {
    let Some((free, size)) = space else {
        return Err("the disk's free space can't be read".into());
    };
    let keep = kept_free(size, most);
    let mb = |b: u64| b.div_ceil(1 << 20);
    Ok((free.saturating_sub(keep), format!("the disk has {} MB free and {} MB is kept free for the system", mb(free), mb(keep))))
}

/// The words of a job stopped for room, before [`room`]'s numbers.
const NO_ROOM: &str = "there isn't room for the rest";

/// Give a stop for room its numbers: what is free, what is kept.
fn say_room(out: &mut Outcome, words: &str) {
    let full = format!("{NO_ROOM} ({words}, or it is far more than the archive's size)");
    for (_, why) in out.unfinished.iter_mut() {
        if why == NO_ROOM {
            why.clone_from(&full);
        }
    }
    if let Some(why) = out.stopped.as_mut().filter(|w| *w == NO_ROOM) {
        why.clone_from(&full);
    }
}

/// One extraction.
pub struct Job<'a> {
    /// The archive's own file name (the new folder is named after it).
    pub archive_name: &'a str,
    pub archive_len: u64,
    pub format: Format,
    /// The whole list, as the decoder sent it.
    pub entries: &'a [Entry],
    /// The indexes to take out, rising; None for all.
    pub pick: Option<&'a [u32]>,
    /// A lower bound on the bytes written than the ratio and the disk
    /// give, if the caller has one.
    pub at_most: Option<u64>,
    /// Space to leave free on the destination's disk ([`KEEP_FREE`]).
    pub keep_free: u64,
    /// What `dest` is.
    pub into: Target,
}

/// Where the entries go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// `dest` is a folder to make a new one in, named after the archive
    /// (a removable stick's folder, which the app holds whole).
    NewFolderIn,
    /// `dest` is the new, empty folder the picker made for this (its
    /// `NewFolder` kind): everything goes straight in.
    Folder,
    /// `dest` is the new, empty file the picker made (its `Save` kind),
    /// for a lone compressed file. On failure it is left empty.
    File,
}

/// How it went. Nothing in it is a failure the person doesn't hear of.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The new folder's name in the destination (or the lone file's).
    pub folder: String,
    pub files: u32,
    pub folders: u32,
    pub bytes: u64,
    /// Entries left out on purpose, with why (links, refused names).
    pub skipped: Vec<(String, String)>,
    /// Entries that didn't finish, with why: nothing of them is left.
    pub unfinished: Vec<(String, String)>,
    /// Why the whole job stopped early (Cancel, a bound, a full disk).
    pub stopped: Option<String>,
}

/// The new folder's name from the archive's (review AR-L4): its archive
/// suffixes off, one component with no `/`, control or bidi characters
/// and no leading `.`, at most 255 bytes; "Archive" when nothing is left.
pub fn folder_name(archive: &str) -> String {
    const SUFFIXES: [&str; 14] = [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".tzst", ".tbz2", ".zip", ".tar", ".gz", ".xz", ".zst", ".bz2"];
    let mut s: String = archive.chars().filter(|&c| !c.is_control() && !is_bidi_control(c) && !limen::picker::is_format_char(c) && c != '/' && c != '\\').collect();
    let lower = s.to_ascii_lowercase();
    if let Some(suf) = SUFFIXES.iter().find(|x| lower.ends_with(*x) && lower.len() > x.len()) {
        s.truncate(s.len() - suf.len());
    }
    let s = s.trim_start_matches('.').trim().to_string();
    let mut s = if s.is_empty() || s == ".." { "Archive".to_string() } else { s };
    atrium_archive_decode::cut(&mut s, MAX_PART);
    s
}

/// Characters that reorder text around them.
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Take out `job`'s entries under `dest` (the picked folder). A new folder
/// named after the archive holds them; a lone compressed file comes out
/// as one new file instead. `cancel` is looked at between chunks;
/// `progress` hears bytes and items done.
pub fn extract(dest: BorrowedFd<'_>, job: &Job<'_>, src: &mut dyn Source, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u32)) -> Result<Outcome, String> {
    let lone = matches!(job.format, Format::Gz | Format::Xz | Format::Zst | Format::Bz2);
    let base = folder_name(job.archive_name);
    let mut out = Outcome::default();
    if job.into == Target::File {
        return into_file(dest, job, src, cancel, progress, base);
    }
    let mut local = if lone || job.into == Target::Folder {
        // A duplicate keeps whatever the descriptor may reach, and no more.
        Local::new(rustix::io::fcntl_dupfd_cloexec(dest, 0).map_err(words)?)
    } else {
        let (fd, name) = new_folder(dest, &base)?;
        out.folder = name;
        Local::new(fd)
    };
    let mut got = extract_into(&mut local, job, src, cancel, progress)?;
    if got.folder.is_empty() {
        got.folder = out.folder;
    }
    Ok(got)
}

/// Take the entries out into the new folder `maker` makes things in.
pub fn extract_into(maker: &mut dyn Maker, job: &Job<'_>, src: &mut dyn Source, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u32)) -> Result<Outcome, String> {
    let lone = matches!(job.format, Format::Gz | Format::Xz | Format::Zst | Format::Bz2);
    let base = folder_name(job.archive_name);
    let mut out = Outcome::default();
    let (disk, room_words) = room(maker.space(), job.keep_free)?;
    let mut w = Writer::new(maker);
    let limit = out_budget(job.archive_len).min(disk).min(job.at_most.unwrap_or(u64::MAX));
    let mut done = 0u32;
    let indexes: Box<dyn Iterator<Item = u32>> = match job.pick {
        Some(p) => Box::new(p.iter().copied()),
        None => Box::new(0..u32::try_from(job.entries.len()).map_err(|_| "too many items")?),
    };
    for index in indexes {
        if cancel.load(Ordering::Relaxed) {
            out.stopped = Some("Cancelled".into());
            break;
        }
        let Some(e) = usize::try_from(index).ok().and_then(|i| job.entries.get(i)) else {
            out.skipped.push((format!("item {index}"), "it isn't in the archive".into()));
            continue;
        };
        let shown = if e.name.is_empty() { base.clone() } else { e.name.clone() };
        let parts: Vec<String> = if lone {
            vec![base.clone()]
        } else {
            match names::parts(&e.name, job.format.backslash_separates()) {
                // Bidi controls are shown in the window but never written:
                // on the disk they'd reorder the name (review A0-L4).
                Ok(p) => p.into_iter().map(|p| p.chars().map(|c| if is_bidi_control(c) || limen::picker::is_format_char(c) { '_' } else { c }).collect()).collect(),
                Err(why) => {
                    out.skipped.push((shown, why.to_string()));
                    continue;
                }
            }
        };
        match e.kind {
            Kind::Link => out.skipped.push((shown, "links aren't taken out".into())),
            Kind::Other => out.skipped.push((shown, "it isn't a file or a folder".into())),
            Kind::Sparse => out.skipped.push((shown, "sparse files aren't supported yet".into())),
            Kind::Dir => match w.dir_for(&parts) {
                Ok(_) => out.folders += 1,
                Err(why) => out.unfinished.push((shown, why)),
            },
            Kind::File if e.encrypted => out.skipped.push((shown, "it needs a password (not yet supported)".into())),
            Kind::File => {
                let room = limit.saturating_sub(out.bytes);
                match w.file(&parts, index, e, room, src, cancel) {
                    Ok((name, n)) => {
                        out.files += 1;
                        out.bytes += n;
                        if lone {
                            out.folder = name;
                        }
                    }
                    Err(Stop::Entry(why)) => out.unfinished.push((shown, why)),
                    Err(Stop::Job(why)) => {
                        out.unfinished.push((shown, why.clone()));
                        out.stopped = Some(why);
                        break;
                    }
                }
            }
        }
        done += 1;
        progress(out.bytes, done);
    }
    say_room(&mut out, &room_words);
    Ok(out)
}

/// A lone compressed file into the file the picker made.
fn into_file(dest: BorrowedFd<'_>, job: &Job<'_>, src: &mut dyn Source, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u32), base: String) -> Result<Outcome, String> {
    let lone = matches!(job.format, Format::Gz | Format::Xz | Format::Zst | Format::Bz2);
    let (true, [e]) = (lone, job.entries) else {
        return Err("only a lone compressed file goes into one file".into());
    };
    if e.kind != Kind::File {
        return Err("only a lone compressed file goes into one file".into());
    }
    let (disk, room_words) = room(space_of(dest), job.keep_free)?;
    let limit = out_budget(job.archive_len).min(disk).min(job.at_most.unwrap_or(u64::MAX));
    let mut out = Outcome { folder: base.clone(), ..Outcome::default() };
    match write_entry(dest, 0, e, limit, src, cancel) {
        Ok(n) => {
            out.files = 1;
            out.bytes = n;
        }
        Err(Stop::Entry(why) | Stop::Job(why)) => {
            // Nothing that looks whole is left behind.
            let _ = at::ftruncate(dest, 0);
            if why == "Cancelled" {
                out.stopped = Some(why.clone());
            }
            out.unfinished.push((base, why));
        }
    }
    progress(out.bytes, 1);
    say_room(&mut out, &room_words);
    Ok(out)
}

enum Stop {
    /// This entry didn't finish; go on with the next.
    Entry(String),
    /// Nothing more should be written.
    Job(String),
}

fn words(e: Errno) -> String {
    std::io::Error::from(e).to_string()
}

/// Make `<base>`, `<base> 2`, ... in `dest` and open it.
fn new_folder(dest: BorrowedFd<'_>, base: &str) -> Result<(OwnedFd, String), String> {
    for k in 1..=1000u32 {
        let name = numbered(base, k, false);
        match at::mkdirat(dest, name.as_str(), Mode::from_raw_mode(0o755)) {
            Ok(()) => return Ok((open_dir(dest, &name)?, name)),
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(format!("Archive couldn't make a folder there: {}", words(e))),
        }
    }
    Err("there are too many folders with that name already".into())
}

fn open_dir(parent: BorrowedFd<'_>, name: &str) -> Result<OwnedFd, String> {
    at::openat(parent, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(words)
}

/// `name` the `k`th time: `a.txt`, `a 2.txt`, `a 3.txt`; a folder keeps
/// its dots (`v1.2 2`). Cut so the result stays one part.
fn numbered(name: &str, k: u32, file: bool) -> String {
    if k == 1 {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if file && i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    let tail = format!(" {k}{ext}");
    let mut stem = stem.to_string();
    atrium_archive_decode::cut(&mut stem, MAX_PART.saturating_sub(tail.len()));
    format!("{stem}{tail}")
}

/// The folders made so far, and the names used in each.
struct Writer<'m> {
    maker: &'m mut dyn Maker,
    /// Archive folder parts to the parts it was made as.
    dirs: HashMap<Vec<String>, Vec<String>>,
    /// Names taken in each made folder (by its made parts).
    taken: HashMap<Vec<String>, HashSet<String>>,
    serial: u64,
}

impl<'m> Writer<'m> {
    fn new(maker: &'m mut dyn Maker) -> Writer<'m> {
        let mut dirs = HashMap::new();
        dirs.insert(Vec::new(), Vec::new());
        Writer { maker, dirs, taken: HashMap::new(), serial: 0 }
    }

    /// The made folder for archive folder `arch`, making it and its
    /// parents as needed. A name already used by a file gets a number
    /// (`a` then `a/b`: the folder is `a 2`, review AR-L3).
    fn dir_for(&mut self, arch: &[String]) -> Result<Vec<String>, String> {
        if let Some(made) = self.dirs.get(arch) {
            return Ok(made.clone());
        }
        let Some((last, up)) = arch.split_last() else { return Ok(Vec::new()) };
        let parent = self.dir_for(up)?;
        for k in 1..=1000u32 {
            let name = numbered(last, k, false);
            if self.taken.get(&parent).is_some_and(|t| t.contains(&name)) {
                continue;
            }
            match self.maker.folder(&parent, &name) {
                Ok(()) => {
                    self.taken.entry(parent.clone()).or_default().insert(name.clone());
                    let mut made = parent.clone();
                    made.push(name);
                    self.dirs.insert(arch.to_vec(), made.clone());
                    return Ok(made);
                }
                Err(Refused::Taken) => {
                    self.taken.entry(parent.clone()).or_default().insert(name);
                }
                Err(Refused::Failed(e)) => return Err(format!("the folder couldn't be made: {e}")),
            }
        }
        Err("too many items with that name".into())
    }

    /// Write one file (review AR-M1, A1-L1): its bytes go to a hidden
    /// part file, which takes its name only once the size and CRC hold
    /// (never replacing: a taken name tries the next number). A crash
    /// leaves only the hidden part, never a file under the real name.
    fn file(&mut self, parts: &[String], index: u32, e: &Entry, room: u64, src: &mut dyn Source, cancel: &AtomicBool) -> Result<(String, u64), Stop> {
        let Some((last, up)) = parts.split_last() else { return Err(Stop::Entry("it has no name".into())) };
        let parent = self.dir_for(up).map_err(Stop::Entry)?;
        let exec = e.mode & 0o111 != 0;
        let mut tries = 0;
        let (part_name, fd) = loop {
            self.serial += 1;
            let mut stem = last.clone();
            atrium_archive_decode::cut(&mut stem, MAX_PART - 30);
            let p = format!(".{stem}.part-{:016x}", self.serial ^ seed());
            match self.maker.part(&parent, &p, exec) {
                Ok(fd) => break (p, fd),
                Err(Refused::Taken) if tries < 100 => tries += 1,
                Err(Refused::Taken) => return Err(Stop::Entry("it couldn't be made: too many part files".into())),
                Err(Refused::Failed(e)) => return Err(Stop::Entry(format!("it couldn't be made: {e}"))),
            }
        };
        let finish = write_entry(fd.as_fd(), index, e, room, src, cancel).and_then(|n| {
            if let Some(t) = e.mtime {
                let ts = Timespec { tv_sec: t, tv_nsec: 0 };
                let _ = at::futimens(&fd, &Timestamps { last_access: ts, last_modification: ts });
            }
            drop(fd);
            let name = self.name_it(&parent, last, &part_name)?;
            Ok((name, n))
        });
        if finish.is_err() {
            self.maker.discard(&parent, &part_name);
        }
        finish
    }

    /// Give the finished part `part` the first free name from `last`.
    fn name_it(&mut self, parent: &[String], last: &str, part: &str) -> Result<String, Stop> {
        for k in 1..=1000u32 {
            let n = numbered(last, k, true);
            if self.taken.get(parent).is_some_and(|t| t.contains(&n)) {
                continue;
            }
            self.taken.entry(parent.to_vec()).or_default().insert(n.clone());
            match self.maker.place(parent, part, &n) {
                Ok(()) => return Ok(n),
                Err(Refused::Taken) => continue,
                Err(Refused::Failed(x)) => return Err(Stop::Entry(format!("it couldn't be named: {x}"))),
            }
        }
        Err(Stop::Entry("too many items with that name".into()))
    }
}

/// A per-process number mixed into part names, so two jobs don't collide.
fn seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.finish()
}

/// Copy entry `index` into `fd`, checking it against what it declared.
fn write_entry(fd: BorrowedFd<'_>, index: u32, e: &Entry, room: u64, src: &mut dyn Source, cancel: &AtomicBool) -> Result<u64, Stop> {
    let mut crc = crc32fast::Hasher::new();
    let mut n = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Stop::Job("Cancelled".into()));
        }
        let (data, end) = src.read(index, n).map_err(Stop::Entry)?;
        let len = data.len() as u64;
        if e.size.is_some_and(|s| n + len > s) {
            return Err(Stop::Entry("it is longer than the archive says".into()));
        }
        if n + len > room {
            return Err(Stop::Job(NO_ROOM.into()));
        }
        let mut rest = &data[..];
        while !rest.is_empty() {
            match rustix::io::write(fd, rest) {
                Ok(0) => return Err(Stop::Job("the disk took nothing more".into())),
                Ok(k) => rest = &rest[k..],
                Err(Errno::INTR) => {}
                Err(Errno::NOSPC) => return Err(Stop::Job("the disk is full".into())),
                Err(x) => return Err(Stop::Entry(words(x))),
            }
        }
        crc.update(&data);
        n += len;
        if end {
            break;
        }
    }
    if e.size.is_some_and(|s| n != s) {
        return Err(Stop::Entry("it is cut short".into()));
    }
    if e.crc32.is_some_and(|c| c != crc.finalize()) {
        return Err(Stop::Entry("its contents don't match its checksum".into()));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_named_after_the_archive_as_one_safe_part() {
        assert_eq!(folder_name("photos.zip"), "photos");
        assert_eq!(folder_name("src-1.2.tar.gz"), "src-1.2");
        assert_eq!(folder_name("A.TGZ"), "A");
        assert_eq!(folder_name("../x.zip"), "x", "no / and no leading dots");
        assert_eq!(folder_name("..zip"), "Archive");
        assert_eq!(folder_name(".zip"), "zip", "a hidden name loses its dot");
        assert_eq!(folder_name("..."), "Archive");
        assert_eq!(folder_name("a\u{202E}b\n.zip"), "ab");
        assert_eq!(folder_name(&"é".repeat(200)).len(), 254, "cut whole at 255 bytes");
    }

    #[test]
    fn jobs_one_after_another_never_take_the_disk_below_its_floor() {
        const MB: u64 = 1 << 20;
        let size = 4900 * MB;
        let keep = kept_free(size, KEEP_FREE);
        assert_eq!(keep, 245 * MB, "a twentieth of a small disk");
        assert_eq!(kept_free(100 * MB, KEEP_FREE), KEEP_FREE_MIN);
        assert_eq!(kept_free(1 << 40, KEEP_FREE), KEEP_FREE, "at most 1 GiB");
        assert_eq!(kept_free(1 << 40, 0), 0, "a job asking for no floor");
        // Each job writes all it may: the floor holds however many run.
        let mut free = 604 * MB;
        for _ in 0..8 {
            let (may, words) = room(Some((free, size)), KEEP_FREE).unwrap();
            free -= may;
            assert!(free >= keep, "{free} below {keep}");
            assert!(words.contains("MB is kept free for the system"), "{words}");
        }
        assert!(room(None, KEEP_FREE).is_err(), "no bound, no extract");
    }

    #[test]
    fn numbers_go_before_the_extension_for_files_only() {
        assert_eq!(numbered("a.txt", 2, true), "a 2.txt");
        assert_eq!(numbered(".bashrc", 2, true), ".bashrc 2");
        assert_eq!(numbered("v1.2", 3, false), "v1.2 3");
        assert!(numbered(&"x".repeat(255), 12, true).len() <= 255);
    }
}
