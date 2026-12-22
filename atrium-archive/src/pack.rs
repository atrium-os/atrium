//! Making a new archive (archive.md §4 New archive): zip or `.tar.gz`
//! from the files and folders the person picked. Nothing parsed here is
//! anyone else's: the inputs are the person's own files, walked with
//! `openat` and `O_NOFOLLOW`, never following a link, never opening
//! anything but a regular file (review AR-L7).

use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::fs::{self as at, AtFlags, Dir, FileType, Mode, OFlags};

/// Items in one new archive, at most.
pub const MAX_ITEMS: usize = 1_000_000;
/// Folders deep, at most.
pub const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackFormat {
    Zip,
    /// `.tar.gz`: opens everywhere. (Not `.tar.zst`: the Rust zstd encoder
    /// panics on a write error, so a full disk would end the app.)
    TarGz,
}

impl PackFormat {
    pub fn extension(self) -> &'static str {
        match self {
            PackFormat::Zip => "zip",
            PackFormat::TarGz => "tar.gz",
        }
    }
}

/// One thing the person picked.
pub enum Input {
    /// A file, as the picker handed it over.
    File { name: String, file: File },
    /// A folder, open (the picker's mount).
    Folder { name: String, dir: OwnedFd },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Packed {
    pub files: u32,
    pub folders: u32,
    pub bytes: u64,
    /// Left out, with why (links, devices, names that aren't text).
    pub skipped: Vec<(String, String)>,
}

/// What an archive format needs from the walk.
trait Sink {
    fn folder(&mut self, path: &str, mtime: i64) -> io::Result<()>;
    fn file(&mut self, path: &str, size: u64, mode: u32, mtime: i64, r: &mut dyn Read) -> io::Result<()>;
    fn finish(self: Box<Self>) -> io::Result<()>;
}

struct ZipSink(zip::ZipWriter<File>);

impl Sink for ZipSink {
    fn folder(&mut self, path: &str, mtime: i64) -> io::Result<()> {
        self.0.add_directory(format!("{path}/"), zip_options(0o755, mtime, 0)).map_err(io::Error::other)
    }

    fn file(&mut self, path: &str, size: u64, mode: u32, mtime: i64, r: &mut dyn Read) -> io::Result<()> {
        self.0.start_file(path, zip_options(mode, mtime, size)).map_err(io::Error::other)?;
        io::copy(r, &mut self.0)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        let f = self.0.finish().map_err(io::Error::other)?;
        f.sync_all()
    }
}

fn zip_options(mode: u32, mtime: i64, size: u64) -> zip::write::SimpleFileOptions {
    let mut o = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(mode & 0o777)
        .large_file(size > u64::from(u32::MAX) - (1 << 20));
    if let Some(t) = zip_time(mtime) {
        o = o.last_modified_time(t);
    }
    o
}

/// A Unix time as zip's local date (UTC), where zip can hold it (1980 to 2107).
fn zip_time(t: i64) -> Option<zip::DateTime> {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    zip::DateTime::from_date_and_time(
        u16::try_from(y).ok()?,
        u8::try_from(m).ok()?,
        u8::try_from(d).ok()?,
        u8::try_from(secs / 3600).ok()?,
        u8::try_from(secs % 3600 / 60).ok()?,
        u8::try_from(secs % 60).ok()?,
    )
    .ok()
}

struct TarSink(tar::Builder<flate2::write::GzEncoder<File>>);

impl TarSink {
    fn header(kind: tar::EntryType, size: u64, mode: u32, mtime: i64) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(size);
        h.set_mode(mode & 0o777);
        h.set_mtime(u64::try_from(mtime).unwrap_or(0));
        h
    }
}

impl Sink for TarSink {
    fn folder(&mut self, path: &str, mtime: i64) -> io::Result<()> {
        let mut h = Self::header(tar::EntryType::Directory, 0, 0o755, mtime);
        self.0.append_data(&mut h, format!("{path}/"), io::empty())
    }

    fn file(&mut self, path: &str, size: u64, mode: u32, mtime: i64, r: &mut dyn Read) -> io::Result<()> {
        let mut h = Self::header(tar::EntryType::Regular, size, mode, mtime);
        // Exactly `size` bytes: a file that grows while packed is cut at
        // what it said, one that shrinks fails (tar can't be patched up).
        let mut exact = Exact { r, left: size };
        self.0.append_data(&mut h, path, &mut exact)
    }

    fn finish(self: Box<Self>) -> io::Result<()> {
        let gz = self.0.into_inner()?;
        let f = gz.finish()?;
        f.sync_all()
    }
}

/// Pack `inputs` into `out` (a new file from the picker's Save). On a
/// failure the half-made archive is emptied, and the person is told.
pub fn pack(inputs: Vec<Input>, format: PackFormat, out: File, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u32)) -> Result<Packed, String> {
    pack_bounded(inputs, format, out, cancel, progress, MAX_ITEMS)
}

/// [`pack`] with at most `max_items` items (files, folders and what is
/// left out) over the whole walk, not per folder (review A3-L3).
pub fn pack_bounded(inputs: Vec<Input>, format: PackFormat, out: File, cancel: &AtomicBool, progress: &mut dyn FnMut(u64, u32), max_items: usize) -> Result<Packed, String> {
    let keep = out.try_clone().map_err(|e| e.to_string())?;
    let sink: Box<dyn Sink> = match format {
        PackFormat::Zip => Box::new(ZipSink(zip::ZipWriter::new(out))),
        PackFormat::TarGz => Box::new(TarSink(tar::Builder::new(flate2::write::GzEncoder::new(out, flate2::Compression::default())))),
    };
    let mut w = Walk { sink, cancel, progress, done: Packed::default(), items: 0, max_items, names: Default::default() };
    let r = w.all(inputs);
    let (sink, done) = (w.sink, w.done);
    let r = r.and_then(|()| sink.finish().map_err(|e| format!("the archive couldn't be written: {e}")));
    if r.is_err() {
        let _ = keep.set_len(0);
        let _ = (&keep).rewind();
    }
    r.map(|()| done)
}

struct Walk<'a> {
    sink: Box<dyn Sink>,
    cancel: &'a AtomicBool,
    progress: &'a mut dyn FnMut(u64, u32),
    done: Packed,
    items: usize,
    max_items: usize,
    /// Top-level names used, so two picks named alike don't collide.
    names: std::collections::HashSet<String>,
}

impl Walk<'_> {
    fn all(&mut self, inputs: Vec<Input>) -> Result<(), String> {
        for i in inputs {
            match i {
                Input::File { name, file } => {
                    let n = self.top(&name);
                    self.tick()?;
                    self.add_file(&n, &file)?;
                }
                Input::Folder { name, dir } => {
                    let n = self.top(&name);
                    self.tick()?;
                    let mtime = at::fstat(&dir).map(|s| s.st_mtime).unwrap_or(0);
                    self.sink.folder(&n, mtime).map_err(|e| format!("the archive couldn't be written: {e}"))?;
                    self.done.folders += 1;
                    self.folder(dir.as_fd(), &n, 1)?;
                }
            }
        }
        Ok(())
    }

    /// A top-level name: one part, not taken yet (`a`, `a 2`).
    fn top(&mut self, name: &str) -> String {
        let base: String = name.chars().filter(|&c| c != '/' && c != '\\' && !c.is_control()).collect();
        let base = if base.is_empty() || base == "." || base == ".." { "item".to_string() } else { base };
        let mut n = base.clone();
        let mut k = 1;
        while !self.names.insert(n.clone()) {
            k += 1;
            n = format!("{base} {k}");
        }
        n
    }

    fn tick(&mut self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        self.items += 1;
        if self.items > self.max_items {
            return Err(format!("more than {} items were picked", self.max_items));
        }
        (self.progress)(self.done.bytes, self.done.files);
        Ok(())
    }

    /// One file, already counted by `tick`.
    fn add_file(&mut self, path: &str, f: &File) -> Result<(), String> {
        let st = at::fstat(f).map_err(|e| format!("{path}: {}", io::Error::from(e)))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            self.done.skipped.push((path.into(), "it isn't a file".into()));
            return Ok(());
        }
        let size = u64::try_from(st.st_size).unwrap_or(0);
        let mut r = Watched { f, cancel: self.cancel, at: 0 };
        // Read from the start, whatever the descriptor's offset.
        self.sink.file(path, size, u32::from(st.st_mode), st.st_mtime, &mut r).map_err(|e| if self.cancel.load(Ordering::Relaxed) { "Cancelled".to_string() } else { format!("{path}: {e}") })?;
        self.done.files += 1;
        self.done.bytes = self.done.bytes.saturating_add(size);
        Ok(())
    }

    fn folder(&mut self, dir: BorrowedFd<'_>, prefix: &str, depth: usize) -> Result<(), String> {
        if depth > MAX_DEPTH {
            self.done.skipped.push((prefix.into(), format!("it is more than {MAX_DEPTH} folders deep")));
            return Ok(());
        }
        let listing = at::openat(dir, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map_err(|e| format!("{prefix}: {}", io::Error::from(e)))?;
        let mut names = Vec::new();
        for e in Dir::read_from(&listing).map_err(|e| format!("{prefix}: {}", io::Error::from(e)))? {
            let e = e.map_err(|e| format!("{prefix}: {}", io::Error::from(e)))?;
            let raw = e.file_name().to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            // What's listed is held until walked: bounded by what the
            // whole walk may still take.
            if self.items + names.len() >= self.max_items {
                return Err(format!("more than {} items were picked", self.max_items));
            }
            names.push(raw.to_vec());
        }
        names.sort();
        for raw in names {
            // Everything counts, what's left out too: `skipped` is bounded.
            self.tick()?;
            let Ok(name) = String::from_utf8(raw.clone()) else {
                self.done.skipped.push((format!("{prefix}/{}", String::from_utf8_lossy(&raw)), "its name isn't text".into()));
                continue;
            };
            let path = format!("{prefix}/{name}");
            let st = match at::statat(dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(s) => s,
                Err(e) => {
                    self.done.skipped.push((path, io::Error::from(e).to_string()));
                    continue;
                }
            };
            match FileType::from_raw_mode(st.st_mode) {
                FileType::Directory => {
                    let sub = match at::openat(dir, name.as_str(), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
                        Ok(d) => d,
                        Err(e) => {
                            self.done.skipped.push((path, io::Error::from(e).to_string()));
                            continue;
                        }
                    };
                    self.sink.folder(&path, st.st_mtime).map_err(|e| format!("the archive couldn't be written: {e}"))?;
                    self.done.folders += 1;
                    self.folder(sub.as_fd(), &path, depth + 1)?;
                }
                FileType::RegularFile => {
                    // NONBLOCK: if a FIFO were swapped in after the stat,
                    // opening it doesn't hang; add_file then sees what it is.
                    match at::openat(dir, name.as_str(), OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()) {
                        Ok(fd) => self.add_file(&path, &File::from(fd))?,
                        Err(e) => self.done.skipped.push((path, io::Error::from(e).to_string())),
                    }
                }
                FileType::Symlink => self.done.skipped.push((path, "links aren't packed".into())),
                _ => self.done.skipped.push((path, "it isn't a file or a folder".into())),
            }
        }
        Ok(())
    }
}

/// Exactly `left` more bytes, or an error.
struct Exact<'a> {
    r: &'a mut dyn Read,
    left: u64,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.left).unwrap_or(usize::MAX).min(buf.len());
        let n = self.r.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::other("it got shorter while it was packed"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// A file read from its start with `pread`, stopping when cancelled.
struct Watched<'a> {
    f: &'a File,
    cancel: &'a AtomicBool,
    at: u64,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("Cancelled"));
        }
        let n = self.f.read_at(buf, self.at)?;
        self.at += n as u64;
        Ok(n)
    }
}
