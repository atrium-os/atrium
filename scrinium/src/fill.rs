//! Filling a new folder for an app (the picker's `Kind::NewFolder`,
//! limen `picker::Fill`, archive.md §16).
//!
//! The app runs as its own uid, which may not write in the person's
//! folders (scrinium.md H1: only Scrinium holds the files group), so the
//! folder it asked for stays ours. It asks for each folder and file in
//! it, one step at a time; we make them as any Save is made (the files
//! group, 0660 or 0770), and hand it only the empty part file to write.
//! Every path is walked from the new folder one level at a time with
//! `O_NOFOLLOW`, so a step reaches nothing outside it; a part may be
//! placed or removed only if we made it for this app.

use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsFd, OwnedFd};

use limen::picker::Fill;
use rustix::fs::{self as at, AtFlags, Mode, OFlags};
use rustix::io::Errno;

/// The most folders and files one filling makes (Archive lists at most
/// 1,000,000 entries).
pub const MAX_ITEMS: u64 = 1_000_000;
/// The most part files handed out and not yet placed or removed.
pub const MAX_OPEN_PARTS: usize = 16;

/// What one step came to.
#[derive(Debug)]
pub enum Answer {
    Done,
    /// A part file, empty and open to write.
    Part(File),
    Refused { why: String, taken: bool },
}

/// One new folder being filled.
pub struct Filler {
    root: OwnedFd,
    parts: HashSet<(Vec<String>, String)>,
    made: u64,
}

fn words(e: Errno) -> String {
    std::io::Error::from(e).to_string()
}

fn refused(why: impl Into<String>) -> Answer {
    Answer::Refused { why: why.into(), taken: false }
}

impl Filler {
    /// `root`: the new folder, as we opened it (`O_DIRECTORY | O_NOFOLLOW`).
    pub fn new(root: File) -> Filler {
        Filler { root: root.into(), parts: HashSet::new(), made: 0 }
    }

    /// Bytes free on the folder's disk and its size, for the app's own
    /// bound (0 and 0 when they can't be read: the app takes nothing).
    pub fn space(&self) -> (u64, u64) {
        at::fstatvfs(&self.root).map(|v| (v.f_bavail.saturating_mul(v.f_frsize), v.f_blocks.saturating_mul(v.f_frsize))).unwrap_or((0, 0))
    }

    /// Folders and files made so far.
    pub fn made(&self) -> u64 {
        self.made
    }

    /// The folder `at` below the new one, never through a link.
    fn dir(&self, at: &[String]) -> Result<OwnedFd, Answer> {
        let mut fd = rustix::io::fcntl_dupfd_cloexec(&self.root, 0).map_err(|e| refused(words(e)))?;
        for p in at {
            if !crate::fs::valid_name(p) {
                return Err(refused("not a name"));
            }
            fd = at::openat(&fd, p.as_str(), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
                .map_err(|e| refused(format!("the folder isn't there: {}", words(e))))?;
        }
        Ok(fd)
    }

    /// Do one step.
    pub fn step(&mut self, step: &Fill) -> Answer {
        match self.try_step(step) {
            Ok(a) | Err(a) => a,
        }
    }

    fn try_step(&mut self, step: &Fill) -> Result<Answer, Answer> {
        match step {
            Fill::Folder { at, name } => {
                self.room()?;
                let dir = self.dir(at)?;
                // The parent's setgid bit (a files-group folder) goes on.
                let sgid = at::fstat(&dir).map(|s| u32::from(s.st_mode) & 0o2000).unwrap_or(0);
                match at::mkdirat(&dir, name.as_str(), Mode::from_raw_mode((0o770 | sgid) as _)) {
                    Ok(()) => {
                        self.made += 1;
                        Ok(Answer::Done)
                    }
                    Err(Errno::EXIST) => Err(Answer::Refused { why: "the name is taken".into(), taken: true }),
                    Err(e) => Err(refused(words(e))),
                }
            }
            Fill::Part { at, part, exec } => {
                self.room()?;
                if self.parts.len() >= MAX_OPEN_PARTS {
                    return Err(refused("too many files at once"));
                }
                let dir = self.dir(at)?;
                let mode = if *exec { 0o770 } else { 0o660 };
                let fd = at::openat(&dir, part.as_str(), OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(mode))
                    .map_err(|e| Answer::Refused { why: words(e), taken: e == Errno::EXIST })?;
                self.parts.insert((at.clone(), part.clone()));
                Ok(Answer::Part(File::from(fd)))
            }
            Fill::Place { at, part, name } => {
                if !self.parts.contains(&(at.clone(), part.clone())) {
                    return Err(refused("that part isn't one made here"));
                }
                let dir = self.dir(at)?;
                let placed = place(&dir, part, name);
                if !matches!(placed, Err(Answer::Refused { taken: true, .. })) {
                    // Placed, or failed for good: the part goes either way.
                    let _ = at::unlinkat(&dir, part.as_str(), AtFlags::empty());
                    self.parts.remove(&(at.clone(), part.clone()));
                }
                placed?;
                self.made += 1;
                Ok(Answer::Done)
            }
            Fill::Discard { at, part } => {
                if !self.parts.remove(&(at.clone(), part.clone())) {
                    return Err(refused("that part isn't one made here"));
                }
                let dir = self.dir(at)?;
                at::unlinkat(&dir, part.as_str(), AtFlags::empty()).map_err(|e| refused(words(e)))?;
                Ok(Answer::Done)
            }
        }
    }

    fn room(&self) -> Result<(), Answer> {
        if self.made >= MAX_ITEMS {
            return Err(refused("that is as many items as one folder takes"));
        }
        Ok(())
    }

    /// The end: parts never placed are removed. Returns what was made.
    pub fn finish(mut self) -> u64 {
        for (at, part) in std::mem::take(&mut self.parts) {
            if let Ok(dir) = self.dir(&at) {
                let _ = at::unlinkat(&dir, part.as_str(), AtFlags::empty());
            }
        }
        self.made
    }
}

impl Drop for Filler {
    fn drop(&mut self) {
        for (at, part) in std::mem::take(&mut self.parts) {
            if let Ok(dir) = self.dir(&at) {
                let _ = at::unlinkat(&dir, part.as_str(), AtFlags::empty());
            }
        }
    }
}

/// Give part `part` the name `name`: `linkat`, which never replaces;
/// where the disk has no hard links (a stick), an `O_EXCL` placeholder
/// holds the name and the part is renamed over it.
fn place(dir: &OwnedFd, part: &str, name: &str) -> Result<(), Answer> {
    let taken = || Answer::Refused { why: "the name is taken".into(), taken: true };
    match at::linkat(dir, part, dir, name, AtFlags::empty()) {
        Ok(()) => Ok(()),
        Err(Errno::EXIST) => Err(taken()),
        Err(Errno::PERM | Errno::OPNOTSUPP | Errno::MLINK | Errno::NOSYS) => {
            match at::openat(dir.as_fd(), name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::from_raw_mode(0o600)) {
                Ok(_) => {}
                Err(Errno::EXIST) => return Err(taken()),
                Err(e) => return Err(refused(words(e))),
            }
            at::renameat(dir, part, dir, name).map_err(|e| {
                let _ = at::unlinkat(dir, name, AtFlags::empty());
                refused(words(e))
            })
        }
        Err(e) => Err(refused(words(e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    fn fresh(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("scrinium-fill-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("new")).unwrap();
        d
    }

    fn filler(d: &std::path::Path) -> Filler {
        Filler::new(File::open(d.join("new")).unwrap())
    }

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn folders_and_files_are_made_ours_and_the_app_only_writes_bytes() {
        let d = fresh("make");
        let mut f = filler(&d);
        assert!(matches!(f.step(&Fill::Folder { at: v(&[]), name: "docs".into() }), Answer::Done));
        assert!(matches!(f.step(&Fill::Folder { at: v(&[]), name: "docs".into() }), Answer::Refused { taken: true, .. }));
        let Answer::Part(mut p) = f.step(&Fill::Part { at: v(&["docs"]), part: ".a.txt.part-1".into(), exec: false }) else { panic!("no part") };
        p.write_all(b"hello").unwrap();
        assert!(matches!(f.step(&Fill::Place { at: v(&["docs"]), part: ".a.txt.part-1".into(), name: "a.txt".into() }), Answer::Done));
        assert_eq!(std::fs::read(d.join("new/docs/a.txt")).unwrap(), b"hello");
        assert!(!d.join("new/docs/.a.txt.part-1").exists(), "the part is gone once placed");
        let mode = std::fs::metadata(d.join("new/docs/a.txt")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode & 0o7000, 0, "never setuid or setgid");
        assert_eq!(mode & 0o111, 0);
        // A program is 0770 at most; still nothing special.
        let Answer::Part(_) = f.step(&Fill::Part { at: v(&[]), part: ".run.part-2".into(), exec: true }) else { panic!() };
        assert!(matches!(f.step(&Fill::Place { at: v(&[]), part: ".run.part-2".into(), name: "run".into() }), Answer::Done));
        let mode = std::fs::metadata(d.join("new/run")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode & 0o7000, 0);
        assert_eq!(f.made(), 3);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_placed_name_is_never_replaced_and_only_our_parts_are_touched() {
        let d = fresh("place");
        std::fs::write(d.join("new/keep.txt"), b"theirs").unwrap();
        let mut f = filler(&d);
        let Answer::Part(mut p) = f.step(&Fill::Part { at: v(&[]), part: ".k.part-1".into(), exec: false }) else { panic!() };
        p.write_all(b"mine").unwrap();
        // Taken: the part stays, for the next number.
        assert!(matches!(f.step(&Fill::Place { at: v(&[]), part: ".k.part-1".into(), name: "keep.txt".into() }), Answer::Refused { taken: true, .. }));
        assert_eq!(std::fs::read(d.join("new/keep.txt")).unwrap(), b"theirs");
        assert!(matches!(f.step(&Fill::Place { at: v(&[]), part: ".k.part-1".into(), name: "keep 2.txt".into() }), Answer::Done));
        // A file we didn't make can't be placed or removed as a part.
        std::fs::write(d.join("new/.x.part-9"), b"theirs").unwrap();
        assert!(matches!(f.step(&Fill::Place { at: v(&[]), part: ".x.part-9".into(), name: "x".into() }), Answer::Refused { taken: false, .. }));
        assert!(matches!(f.step(&Fill::Discard { at: v(&[]), part: ".x.part-9".into() }), Answer::Refused { .. }));
        assert!(d.join("new/.x.part-9").exists());
        // A part never handed out twice under one name.
        let Answer::Part(_) = f.step(&Fill::Part { at: v(&[]), part: ".y.part-1".into(), exec: false }) else { panic!() };
        assert!(matches!(f.step(&Fill::Part { at: v(&[]), part: ".y.part-1".into(), exec: false }), Answer::Refused { taken: true, .. }));
        assert!(matches!(f.step(&Fill::Discard { at: v(&[]), part: ".y.part-1".into() }), Answer::Done));
        assert!(!d.join("new/.y.part-1").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nothing_outside_the_new_folder_is_reached() {
        let d = fresh("out");
        std::os::unix::fs::symlink("..", d.join("new/up")).unwrap();
        std::fs::create_dir_all(d.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), d.join("new/far")).unwrap();
        let mut f = filler(&d);
        for at in [v(&["up"]), v(&["far"]), v(&[".."]), v(&["nothere"])] {
            assert!(matches!(f.step(&Fill::Folder { at: at.clone(), name: "x".into() }), Answer::Refused { .. }), "{at:?}");
            assert!(matches!(f.step(&Fill::Part { at, part: ".p.part-1".into(), exec: false }), Answer::Refused { .. }));
        }
        assert!(!d.join("x").exists() && !d.join("elsewhere/x").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn parts_left_at_the_end_are_removed_and_open_parts_are_bounded() {
        let d = fresh("end");
        let mut f = filler(&d);
        for i in 0..MAX_OPEN_PARTS {
            assert!(matches!(f.step(&Fill::Part { at: v(&[]), part: format!(".p.part-{i}"), exec: false }), Answer::Part(_)));
        }
        assert!(matches!(f.step(&Fill::Part { at: v(&[]), part: ".q.part-1".into(), exec: false }), Answer::Refused { taken: false, .. }));
        assert_eq!(f.finish(), 0);
        assert_eq!(std::fs::read_dir(d.join("new")).unwrap().count(), 0, "no part is left behind");
        let _ = std::fs::remove_dir_all(&d);
    }
}
