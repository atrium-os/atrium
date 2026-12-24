//! A walk of a person's folder for a library app (photos.md §3, music.md
//! §3): every folder beneath the root opened `O_NOFOLLOW`, relative to the
//! folder above, so a link is never followed; at most [`MAX_DEPTH`] levels,
//! [`MAX_ENTRIES`] entries a folder, [`MAX_WALK_ENTRIES`] in all, and the
//! app's own cap on files. A file is known by its [`Identity`] (PH-M4),
//! and [`open_found`] opens only the file the walk saw.
#![forbid(unsafe_code)]

use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::rc::Rc;

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

/// The deepest folder walked below the root.
pub const MAX_DEPTH: usize = 32;
/// The most entries read from one folder (a folder of more is cut, and said).
pub const MAX_ENTRIES: usize = 1_000_000;
/// The longest path kept, in bytes.
pub const MAX_PATH: usize = 4096;
/// Who a file is (PH-M4): device, inode and birth time. A reused inode has
/// another birth time, so it is another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub birth: i64,
}

impl Identity {
    /// A name for a file derived from this one (a thumbnail, a cover):
    /// `<dev>-<ino>-<birth>` in hex, then `.ext`.
    pub fn derived_name(&self, ext: &str) -> String {
        format!("{:x}-{:x}-{:x}.{ext}", self.dev, self.ino, self.birth)
    }
}

/// A file the walk found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its path below the root, `/`-separated, as the bytes of its names.
    pub path: String,
    pub id: Identity,
    pub size: u64,
    /// Last change, seconds.
    pub mtime: i64,
}

/// What the walk found, and what it had to leave out.
#[derive(Debug, Default)]
pub struct Walk {
    pub found: Vec<Found>,
    /// Files past the app's cap, folders past [`MAX_DEPTH`], names
    /// that aren't UTF-8 or are too long, links: counted, never followed.
    pub left_out: usize,
    /// Folders that couldn't be opened or read, with why.
    pub refused: Vec<(String, String)>,
}

/// The most entries read in the whole walk (folders and files of any kind).
pub const MAX_WALK_ENTRIES: usize = 2_000_000;

/// Walk `root`, an open folder, for the files whose names end in one of
/// `kinds` (no dot, any case), at most `max_files`. A folder waits on the stack as its parent's
/// descriptor and its name, and is opened only when its turn comes, so at
/// most [`MAX_DEPTH`] folders are open at once, however many are waiting.
pub fn walk(root: &impl AsFd, kinds: &[&str], max_files: usize) -> Walk {
    let mut w = Walk::default();
    let Ok(top) = rustix::fs::openat(root, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()) else {
        w.refused.push((String::new(), "the folder can't be opened".into()));
        return w;
    };
    // (parent, name in it, path below the root, depth); the root has no parent.
    type Pending = (Option<Rc<OwnedFd>>, String, String, usize);
    let mut stack: Vec<Pending> = vec![(None, String::new(), String::new(), 0)];
    let mut top = Some(top);
    let mut entries = 0usize;
    while let Some((parent, name, at, depth)) = stack.pop() {
        let dir = match parent {
            None => match top.take() { Some(t) => t, None => continue },
            Some(p) => match rustix::fs::openat(&*p, name.as_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()) {
                Ok(d) => d,
                Err(e) => { w.refused.push((at, e.to_string())); continue }
            },
        };
        let dir = Rc::new(dir);
        let Ok(rd) = rustix::fs::Dir::read_from(&*dir) else {
            w.refused.push((at, "can't be read".into()));
            continue;
        };
        for (n, e) in rd.enumerate() {
            entries += 1;
            if n >= MAX_ENTRIES || entries > MAX_WALK_ENTRIES {
                w.left_out += 1;
                break;
            }
            let Ok(e) = e else { break };
            let raw = e.file_name().to_bytes();
            if raw == b"." || raw == b".." {
                continue;
            }
            let Ok(n) = std::str::from_utf8(raw).map(str::to_string) else {
                w.left_out += 1;
                continue;
            };
            if n.starts_with('.') {
                continue; // hidden: not one of the person's
            }
            let path = if at.is_empty() { n.clone() } else { format!("{at}/{n}") };
            if path.len() > MAX_PATH {
                w.left_out += 1;
                continue;
            }
            let Ok(st) = rustix::fs::statat(&*dir, n.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW) else { continue };
            match rustix::fs::FileType::from_raw_mode(st.st_mode as _) {
                rustix::fs::FileType::Directory if depth + 1 > MAX_DEPTH => w.left_out += 1,
                rustix::fs::FileType::Directory => stack.push((Some(dir.clone()), n, path, depth + 1)),
                rustix::fs::FileType::RegularFile if is_kind(&n, kinds) => {
                    if w.found.len() >= max_files {
                        w.left_out += 1;
                        continue;
                    }
                    w.found.push(Found { path, id: identity(&st), size: st.st_size as u64, mtime: st.st_mtime as i64 });
                }
                rustix::fs::FileType::Symlink => w.left_out += 1,
                _ => {}
            }
        }
        if entries > MAX_WALK_ENTRIES {
            break;
        }
    }
    w.found.sort_by(|a, b| a.path.cmp(&b.path));
    w
}

/// Open the file `found` names, for the decoder (PH2-M2): each folder
/// on its path and the file itself `O_NOFOLLOW` from `root`, and the file
/// must still be the one the walk saw (identity and size), or it is
/// refused: a file swapped in after the walk never gets that record.
pub fn open_found(root: &impl AsFd, found: &Found) -> std::io::Result<fs::File> {
    let mut parts: Vec<&str> = found.path.split('/').collect();
    let Some(last) = parts.pop() else { return Err(std::io::ErrorKind::InvalidInput.into()) };
    let mut dir = rustix::fs::openat(root, ".", OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    for p in parts {
        if p.is_empty() || p == "." || p == ".." {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        dir = rustix::fs::openat(&dir, p, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
    }
    let f = rustix::fs::openat(&dir, last, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())?;
    let st = rustix::fs::fstat(&f)?;
    if rustix::fs::FileType::from_raw_mode(st.st_mode as _) != rustix::fs::FileType::RegularFile
        || identity(&st) != found.id || st.st_size as u64 != found.size
    {
        return Err(std::io::Error::other(format!("{}: not the file the walk saw", found.path)));
    }
    Ok(fs::File::from(f))
}

/// Whether `name` ends in one of `kinds`.
pub fn is_kind(name: &str, kinds: &[&str]) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| kinds.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

fn identity(st: &rustix::fs::Stat) -> Identity {
    #[cfg(target_os = "freebsd")]
    let birth = st.st_birthtime as i64;
    // Elsewhere (host tests) the change time stands in.
    #[cfg(not(target_os = "freebsd"))]
    let birth = st.st_ctime as i64;
    Identity { dev: st.st_dev as u64, ino: st.st_ino as u64, birth }
}


/// A record an app keeps of a file the walk found: kept only while the
/// file at its path is still the same one ([`reconcile`]).
pub trait Kept {
    fn id(&self) -> Identity;
    fn size(&self) -> u64;
    fn mtime(&self) -> i64;
}

/// What [`reconcile`] changed.
#[derive(Debug)]
pub struct Reconciled<R> {
    /// Files new or changed since the last walk, newest first: to be read.
    pub to_read: Vec<String>,
    /// Records dropped (the file gone, or another file at its path now),
    /// for the app to remove what it derived from them.
    pub dropped: Vec<R>,
}

/// Make `records` (by path) agree with `walk`. A record stays only when its
/// path, identity, size and change time all still hold (PH-M2); any other
/// is dropped, never moved to another file, and the file at that path (if
/// any) is read afresh.
pub fn reconcile<R: Kept>(records: &mut std::collections::BTreeMap<String, R>, walk: &Walk) -> Reconciled<R> {
    let found: std::collections::BTreeMap<&str, &Found> = walk.found.iter().map(|f| (f.path.as_str(), f)).collect();
    let mut dropped = Vec::new();
    for (path, r) in std::mem::take(records) {
        match found.get(path.as_str()) {
            Some(f) if f.id == r.id() && f.size == r.size() && f.mtime == r.mtime() => {
                records.insert(path, r);
            }
            _ => dropped.push(r),
        }
    }
    let mut to_read: Vec<String> = walk.found.iter().filter(|f| !records.contains_key(&f.path)).map(|f| f.path.clone()).collect();
    to_read.sort_by_key(|p| std::cmp::Reverse(found.get(p.as_str()).map_or(0, |f| f.mtime)));
    Reconciled { to_read, dropped }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(p: &std::path::Path) -> OwnedFd {
        rustix::fs::open(p, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap()
    }

    #[test]
    fn only_the_kinds_asked_for_no_links_and_the_cap_holds() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("a/b")).unwrap();
        std::fs::write(t.path().join("a/one.flac"), b"1").unwrap();
        std::fs::write(t.path().join("a/b/two.MP3"), b"22").unwrap();
        std::fs::write(t.path().join("a/three.jpg"), b"3").unwrap();
        std::fs::write(t.path().join(".hidden.mp3"), b"h").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", t.path().join("link.mp3")).unwrap();
        let w = walk(&open(t.path()), &["flac", "mp3"], 10);
        assert_eq!(w.found.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a/b/two.MP3", "a/one.flac"]);
        assert_eq!(w.left_out, 1, "the link");
        let w = walk(&open(t.path()), &["flac", "mp3"], 1);
        assert_eq!((w.found.len(), w.left_out), (1, 2), "the cap, and the link");
        let f = &walk(&open(t.path()), &["flac"], 10).found[0];
        assert!(open_found(&open(t.path()), f).is_ok());
        std::fs::write(t.path().join("a/one.flac"), b"other size").unwrap();
        assert!(open_found(&open(t.path()), f).is_err(), "not the file the walk saw");
        assert_eq!(f.id.derived_name("cover"), format!("{:x}-{:x}-{:x}.cover", f.id.dev, f.id.ino, f.id.birth));
    }

    struct R(Found);
    impl Kept for R {
        fn id(&self) -> Identity { self.0.id }
        fn size(&self) -> u64 { self.0.size }
        fn mtime(&self) -> i64 { self.0.mtime }
    }

    #[test]
    fn a_record_stays_only_while_its_file_does() {
        let t = tempfile::tempdir().unwrap();
        for n in ["a.mp3", "b.mp3", "c.mp3"] {
            std::fs::write(t.path().join(n), n).unwrap();
        }
        let w = walk(&open(t.path()), &["mp3"], 10);
        let mut records: std::collections::BTreeMap<String, R> = w.found.iter().map(|f| (f.path.clone(), R(f.clone()))).collect();
        assert!(reconcile(&mut records, &w).to_read.is_empty() && records.len() == 3);
        std::fs::remove_file(t.path().join("a.mp3")).unwrap();
        std::fs::write(t.path().join("b.mp3"), "longer than before").unwrap();
        std::fs::write(t.path().join("d.mp3"), "d").unwrap();
        let c = reconcile(&mut records, &walk(&open(t.path()), &["mp3"], 10));
        let mut dropped: Vec<&str> = c.dropped.iter().map(|r| r.0.path.as_str()).collect();
        dropped.sort();
        assert_eq!(dropped, ["a.mp3", "b.mp3"]);
        let mut to_read = c.to_read.clone();
        to_read.sort();
        assert_eq!(to_read, ["b.mp3", "d.mp3"]);
        assert_eq!(records.keys().collect::<Vec<_>>(), ["c.mp3"]);
    }
}
