//! `$HOME/clock.toml` (clock.md §2, §7): the alarms, cities and recent
//! timers, read and changed by the window and by the `clock` command. Each
//! change takes the lock for that one edit (read, change, atomic replace)
//! and lets go; nothing holds it for life, so a resident Clock never
//! leaves the command read-only.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::model::Book;

pub const NAME: &str = "clock.toml";
/// The file's largest size.
pub const MAX_FILE: u64 = 64 << 10;
/// How long an edit waits for the other side's edit to finish.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// The folder's lock, held while it lives.
struct Lock(File);

impl Lock {
    fn take(dir: &Path) -> io::Result<Lock> {
        let f = OpenOptions::new().read(true).write(true).create(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(dir.join(".lock"))?;
        let until = Instant::now() + LOCK_WAIT;
        loop {
            // SAFETY: flock on a descriptor `f` owns, open for this call.
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Lock(f));
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) || Instant::now() >= until {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "Clock's file is being changed elsewhere; try again"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: as in take; the descriptor closes after this anyway.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// What reading the file found.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    Ok,
    /// No file yet.
    New,
    /// Unreadable: kept aside as `clock.toml.bad`, starting empty.
    Bad(String),
}

/// Reads the book: a regular file, never through a link, at most
/// [`MAX_FILE`], TOML, every value then brought within bounds.
fn read(dir: &Path) -> (Book, Found) {
    let p = dir.join(NAME);
    let f = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Book::default(), Found::New),
        Err(e) => return (Book::default(), Found::Bad(e.to_string())),
    };
    let why = match f.metadata() {
        Ok(m) if !m.is_file() => "it isn't a file".to_string(),
        Ok(m) if m.len() > MAX_FILE => "it is over 64 KiB".to_string(),
        Err(e) => e.to_string(),
        Ok(_) => {
            let mut s = String::new();
            match f.take(MAX_FILE + 1).read_to_string(&mut s) {
                Ok(_) => match toml::from_str::<Book>(&s) {
                    Ok(b) => return (b.bounded(), Found::Ok),
                    Err(e) => format!("it isn't Clock's format ({})", e.message()),
                },
                Err(e) => e.to_string(),
            }
        }
    };
    (Book::default(), Found::Bad(why))
}

fn write(dir: &Path, b: &Book) -> io::Result<()> {
    let text = toml::to_string(b).map_err(io::Error::other)?;
    let mut tmp = PathBuf::from(dir);
    let mut r = [0u8; 8];
    // SAFETY: getrandom writes at most `r.len()` bytes into `r`.
    if unsafe { libc::getrandom(r.as_mut_ptr().cast(), r.len(), 0) } != r.len() as isize {
        return Err(io::Error::last_os_error());
    }
    tmp.push(format!(".tmp-{}", r.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&tmp)?;
    let done = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).and_then(|()| fs::rename(&tmp, dir.join(NAME)));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done?;
    File::open(dir)?.sync_all()
}

/// The folder Clock keeps its file in.
pub struct Folder {
    dir: PathBuf,
}

impl Folder {
    /// Makes `dir` (0700) if it isn't there.
    pub fn open(dir: &Path) -> io::Result<Folder> {
        fs::create_dir_all(dir)?;
        let md = fs::symlink_metadata(dir)?;
        if !md.is_dir() {
            return Err(io::Error::other("Clock's folder isn't a folder"));
        }
        Ok(Folder { dir: dir.to_path_buf() })
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(NAME)
    }

    /// The book as it is now. A bad file is moved aside (under the lock)
    /// so the next write doesn't lose it.
    pub fn load(&self) -> io::Result<(Book, Found)> {
        let _l = Lock::take(&self.dir)?;
        let (b, found) = read(&self.dir);
        if let Found::Bad(_) = &found {
            // A fresh name each time: an earlier bad file is kept too.
            let mut r = [0u8; 4];
            // SAFETY: getrandom writes at most `r.len()` bytes into `r`.
            unsafe { libc::getrandom(r.as_mut_ptr().cast(), r.len(), 0) };
            let tag: String = r.iter().map(|b| format!("{b:02x}")).collect();
            let _ = fs::rename(self.path(), self.dir.join(format!("{NAME}.bad-{tag}")));
        }
        Ok((b, found))
    }

    /// One edit: read the book as it is now, change it, write it back.
    /// What `f` returns comes back; an error from `f` writes nothing.
    pub fn edit<T, E: From<io::Error>>(&self, f: impl FnOnce(&mut Book) -> Result<T, E>) -> Result<(T, Book), E> {
        let _l = Lock::take(&self.dir)?;
        let (mut b, found) = read(&self.dir);
        if let Found::Bad(why) = found {
            return Err(io::Error::other(format!("Clock's file can't be read: {why}")).into());
        }
        let out = f(&mut b)?;
        write(&self.dir, &b)?;
        Ok((out, b))
    }
}
