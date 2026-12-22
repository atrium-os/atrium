//! Taking entries out (archive.md §4 Extract, §5): every name checked
//! again, every file and folder made with `openat`/`mkdirat` under one new
//! folder, one level at a time with `O_NOFOLLOW`, each file written as a
//! hidden part file and renamed in only when its size and CRC hold.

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

/// Space left free on the disk after extracting, at least.
pub const KEEP_FREE: u64 = 1 << 30;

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
    let mut s: String = archive.chars().filter(|&c| !c.is_control() && !is_bidi_control(c) && c != '/' && c != '\\').collect();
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
    let mut w = if lone || job.into == Target::Folder {
        // A duplicate keeps whatever the descriptor may reach, and no more.
        Writer::new(rustix::io::fcntl_dupfd_cloexec(dest, 0).map_err(words)?)
    } else {
        let (fd, name) = new_folder(dest, &base)?;
        out.folder = name;
        Writer::new(fd)
    };
    let free = at::fstatvfs(&w.root).map(|v| v.f_bavail.saturating_mul(v.f_frsize)).unwrap_or(u64::MAX);
    let limit = out_budget(job.archive_len).min(free.saturating_sub(job.keep_free)).min(job.at_most.unwrap_or(u64::MAX));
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
                Ok(p) => p.into_iter().map(|p| p.chars().map(|c| if is_bidi_control(c) || matches!(c, '\u{2028}' | '\u{2029}') { '_' } else { c }).collect()).collect(),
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
    let free = at::fstatvfs(dest).map(|v| v.f_bavail.saturating_mul(v.f_frsize)).unwrap_or(u64::MAX);
    let limit = out_budget(job.archive_len).min(free.saturating_sub(job.keep_free)).min(job.at_most.unwrap_or(u64::MAX));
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
struct Writer {
    root: OwnedFd,
    /// Archive folder parts to the parts it was made as.
    dirs: HashMap<Vec<String>, Vec<String>>,
    /// Names taken in each made folder (by its made parts).
    taken: HashMap<Vec<String>, HashSet<String>>,
    /// The last folder opened, kept for the next file in it.
    open: Option<(Vec<String>, OwnedFd)>,
    serial: u64,
}

impl Writer {
    fn new(root: OwnedFd) -> Writer {
        let mut dirs = HashMap::new();
        dirs.insert(Vec::new(), Vec::new());
        Writer { root, dirs, taken: HashMap::new(), open: None, serial: 0 }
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
        let pfd = self.dir_fd(&parent)?;
        for k in 1..=1000u32 {
            let name = numbered(last, k, false);
            if self.taken.get(&parent).is_some_and(|t| t.contains(&name)) {
                continue;
            }
            match at::mkdirat(&pfd, name.as_str(), Mode::from_raw_mode(0o755)) {
                Ok(()) => {
                    self.taken.entry(parent.clone()).or_default().insert(name.clone());
                    let mut made = parent.clone();
                    made.push(name);
                    self.dirs.insert(arch.to_vec(), made.clone());
                    return Ok(made);
                }
                Err(Errno::EXIST) => {
                    self.taken.entry(parent.clone()).or_default().insert(name);
                }
                Err(e) => return Err(format!("the folder couldn't be made: {}", words(e))),
            }
        }
        Err("too many items with that name".into())
    }

    /// An open descriptor for made folder `made`, walked from the root one
    /// level at a time, never through a link.
    fn dir_fd(&mut self, made: &[String]) -> Result<OwnedFd, String> {
        if let Some((p, fd)) = &self.open {
            if p == made {
                return fd.try_clone().map_err(|e| e.to_string());
            }
        }
        let mut fd = self.root.try_clone().map_err(|e| e.to_string())?;
        for part in made {
            fd = open_dir(fd.as_fd(), part)?;
        }
        self.open = Some((made.to_vec(), fd.try_clone().map_err(|e| e.to_string())?));
        Ok(fd)
    }

    /// Write one file (review AR-M1, A1-L1): its bytes go to a hidden
    /// part file, which takes its name only once the size and CRC hold, by
    /// `linkat` (which never replaces: a taken name tries the next
    /// number) and then removing the part. A crash leaves only the hidden
    /// part, never a file under the real name. Where the disk refuses hard
    /// links, an `O_EXCL` placeholder holds the name and the part is
    /// renamed over it.
    fn file(&mut self, parts: &[String], index: u32, e: &Entry, room: u64, src: &mut dyn Source, cancel: &AtomicBool) -> Result<(String, u64), Stop> {
        let Some((last, up)) = parts.split_last() else { return Err(Stop::Entry("it has no name".into())) };
        let parent = self.dir_for(up).map_err(Stop::Entry)?;
        let dir = self.dir_fd(&parent).map_err(Stop::Entry)?;
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        // The final mode now: no fchmod later (a picker folder's
        // descriptor doesn't allow it, review A3-L1). The part is hidden
        // until it is linked in.
        let mode = if e.mode & 0o111 != 0 { 0o755 } else { 0o644 };
        let (part_name, fd) = loop {
            self.serial += 1;
            let mut stem = last.clone();
            atrium_archive_decode::cut(&mut stem, MAX_PART - 30);
            let p = format!(".{stem}.part-{:016x}", self.serial ^ seed());
            match at::openat(&dir, p.as_str(), flags, Mode::from_raw_mode(mode)) {
                Ok(fd) => break (p, fd),
                Err(Errno::EXIST) => continue,
                Err(e) => return Err(Stop::Entry(format!("it couldn't be made: {}", words(e)))),
            }
        };
        let finish = write_entry(fd.as_fd(), index, e, room, src, cancel).and_then(|n| {
            if let Some(t) = e.mtime {
                let ts = Timespec { tv_sec: t, tv_nsec: 0 };
                let _ = at::futimens(&fd, &Timestamps { last_access: ts, last_modification: ts });
            }
            let name = self.name_it(&dir, &parent, last, &part_name)?;
            Ok((name, n))
        });
        // Whether it was named or not, the part goes.
        let _ = at::unlinkat(&dir, part_name.as_str(), at::AtFlags::empty());
        finish
    }

    /// Give the finished part `part` the first free name from `last`.
    fn name_it(&mut self, dir: &OwnedFd, parent: &[String], last: &str, part: &str) -> Result<String, Stop> {
        for k in 1..=1000u32 {
            let n = numbered(last, k, true);
            if self.taken.get(parent).is_some_and(|t| t.contains(&n)) {
                continue;
            }
            self.taken.entry(parent.to_vec()).or_default().insert(n.clone());
            match at::linkat(dir, part, dir, n.as_str(), at::AtFlags::empty()) {
                Ok(()) => return Ok(n),
                Err(Errno::EXIST) => continue,
                Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK | Errno::NOSYS) => {
                    // No hard links here: hold the name, then rename over it.
                    match at::openat(dir, n.as_str(), OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600)) {
                        Ok(_) => {}
                        Err(Errno::EXIST) => continue,
                        Err(x) => return Err(Stop::Entry(format!("it couldn't be named: {}", words(x)))),
                    }
                    return match at::renameat(dir, part, dir, n.as_str()) {
                        Ok(()) => Ok(n),
                        Err(x) => {
                            let _ = at::unlinkat(dir, n.as_str(), at::AtFlags::empty());
                            Err(Stop::Entry(format!("it couldn't be named: {}", words(x))))
                        }
                    };
                }
                Err(x) => return Err(Stop::Entry(format!("it couldn't be named: {}", words(x)))),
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
            return Err(Stop::Job("there isn't room for the rest (the disk, or far more than the archive's size)".into()));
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
    fn numbers_go_before_the_extension_for_files_only() {
        assert_eq!(numbered("a.txt", 2, true), "a 2.txt");
        assert_eq!(numbered(".bashrc", 2, true), ".bashrc 2");
        assert_eq!(numbered("v1.2", 3, false), "v1.2 3");
        assert!(numbered(&"x".repeat(255), 12, true).len() <= 255);
    }
}
