//! An app's overlay after its uid changed (homes.md §2): what the old uid
//! made there becomes the new uid's, so the app can read its own data.
//!
//! The walk goes by descriptor (`openat` with `O_NOFOLLOW`, `fstatat` and
//! `fchownat` with `AT_SYMLINK_NOFOLLOW`, relative to a directory already
//! open), so a process of the old uid swapping a folder for a link while
//! it runs can't steer root's chown anywhere else.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The most entries one rehome looks at. An overlay holds the app's own
/// files; past this it stops, with the overlay's root left the old uid's,
/// so the next launch tries again.
pub const MOST: usize = 1_000_000;

/// The deepest folder a rehome enters.
pub const DEEPEST: usize = 256;

/// What [`rehome`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rehomed {
    /// Entries given to the new uid, the overlay's root included.
    pub moved: usize,
    /// Regular files of the old uid with more than one link, left as they
    /// are: a hard link could be another person's file under a name the
    /// app made, and chowning it would hand that file to the app.
    pub linked: usize,
}

fn last() -> io::Error {
    io::Error::last_os_error()
}

fn stat_at(dir: &OwnedFd, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: an all-zero `stat` is a valid value for fstatat to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live directory descriptor, a NUL-ended name and a stat
    // buffer on the stack.
    if unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(last());
    }
    Ok(st)
}

fn open_dir_at(dir: &OwnedFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: a live directory descriptor and a NUL-ended name.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last());
    }
    // SAFETY: openat just returned this descriptor, owned by no one else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn chown_at(dir: &OwnedFd, name: &CStr, to: u32) -> io::Result<()> {
    // SAFETY: a live directory descriptor and a NUL-ended name.
    if unsafe { libc::fchownat(dir.as_raw_fd(), name.as_ptr(), to, to, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(last());
    }
    Ok(())
}

/// The names in the directory `dir`, without `.` and `..`, each counted
/// in `seen` as it is read.
fn names(dir: &OwnedFd, seen: &mut usize, most: usize) -> io::Result<Vec<CString>> {
    // A second descriptor for the stream, which closedir closes.
    // SAFETY: dup of a live descriptor.
    let fd = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(last());
    }
    // SAFETY: fd is ours; on success the stream owns it.
    let d = unsafe { libc::fdopendir(fd) };
    if d.is_null() {
        let e = last();
        // SAFETY: fdopendir failed, so fd is still ours to close.
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let mut out = Vec::new();
    let r = loop {
        // SAFETY: a live stream from fdopendir.
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break Ok(out);
        }
        // SAFETY: readdir returned a live entry whose d_name is NUL-ended.
        let n = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if n.to_bytes() == b"." || n.to_bytes() == b".." {
            continue;
        }
        *seen += 1;
        if *seen > most {
            break Err(io::Error::other(format!("more than {most} entries")));
        }
        out.push(n.to_owned());
    };
    // SAFETY: the stream from fdopendir, closed once.
    unsafe { libc::closedir(d) };
    r
}

struct Walk {
    dev: libc::dev_t,
    old: u32,
    new: u32,
    most: usize,
    seen: usize,
    done: Rehomed,
}

fn walk(w: &mut Walk, dir: &OwnedFd, depth: usize) -> io::Result<()> {
    if depth > DEEPEST {
        return Err(io::Error::other(format!("deeper than {DEEPEST} folders")));
    }
    for n in names(dir, &mut w.seen, w.most)? {
        let st = stat_at(dir, &n)?;
        if st.st_dev != w.dev {
            continue;
        }
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            let sub = open_dir_at(dir, &n)?;
            walk(w, &sub, depth + 1)?;
        }
        if st.st_uid != w.old {
            continue;
        }
        if st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_nlink > 1 {
            w.done.linked += 1;
            continue;
        }
        chown_at(dir, &n, w.new)?;
        w.done.moved += 1;
    }
    Ok(())
}

/// Give every entry under `dir` owned by `old` to `new`, uid and gid, and
/// then `dir` itself, last, so a walk that fails leaves `dir` the old
/// uid's for the next try. Never follows a link, never leaves `dir`'s
/// file system, touches nothing another uid owns, skips hard-linked files.
pub fn rehome(dir: &Path, old: u32, new: u32) -> io::Result<Rehomed> {
    rehome_most(dir, old, new, MOST)
}

fn rehome_most(dir: &Path, old: u32, new: u32, most: usize) -> io::Result<Rehomed> {
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in the path"))?;
    // SAFETY: a NUL-ended path.
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last());
    }
    // SAFETY: open just returned this descriptor.
    let top = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: an all-zero `stat` is a valid value for fstat to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a live descriptor and a stat buffer on the stack.
    if unsafe { libc::fstat(top.as_raw_fd(), &mut st) } != 0 {
        return Err(last());
    }
    let mut w = Walk { dev: st.st_dev, old, new, most, seen: 0, done: Rehomed::default() };
    walk(&mut w, &top, 0)?;
    if st.st_uid == old {
        // SAFETY: a live descriptor.
        if unsafe { libc::fchown(top.as_raw_fd(), new, new) } != 0 {
            return Err(last());
        }
        w.done.moved += 1;
    }
    Ok(w.done)
}

/// The uid, other than `app` and root, owning `dir` or an entry within
/// two levels of it (the app's home and what is in it): an overlay an
/// earlier launch moved only in part. Only this app's uids and root ever
/// own entries in its overlay (it is 0700 under root's folders), so that
/// uid is an earlier uid of this app. Read-only; [`rehome`] does the rest.
pub fn stray_owner(dir: &Path, app: u32) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let odd = |m: &std::fs::Metadata| (m.uid() != app && m.uid() != 0).then_some(m.uid());
    let m = std::fs::symlink_metadata(dir).ok()?;
    if let Some(u) = odd(&m) {
        return Some(u);
    }
    let mut look = 0usize;
    for e in std::fs::read_dir(dir).ok()?.flatten().take(4096) {
        let Ok(m) = e.path().symlink_metadata() else { continue };
        if let Some(u) = odd(&m) {
            return Some(u);
        }
        if m.is_dir() {
            for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                look += 1;
                if look > 4096 {
                    return None;
                }
                if let Some(u) = f.path().symlink_metadata().ok().as_ref().and_then(odd) {
                    return Some(u);
                }
            }
        }
    }
    None
}

/// Whether `old` may be taken for an earlier uid of `app`: an app uid
/// (`base..=top`, as jaild's window, never a system service's, which sit above `top`) that
/// the registry binds to no other app (`bound_to`).
pub fn earlier_app_uid(old: u32, base: u32, top: u32, bound_to: Option<&str>, app: &str) -> bool {
    (base..=top).contains(&old) && bound_to.is_none_or(|a| a == app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    fn tree(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("rehome-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("home/.local")).unwrap();
        fs::write(d.join("home/clock.toml"), b"x").unwrap();
        fs::write(d.join("home/.lock"), b"").unwrap();
        d
    }

    // Runs as an unprivileged user too: "old" and "new" are both this
    // uid, so the walk's choices are what is checked, by counts.
    #[test]
    fn the_old_uids_entries_move_and_hard_links_stay() {
        let d = tree("move");
        let me = fs::metadata(&d).unwrap().uid();
        fs::hard_link(d.join("home/clock.toml"), d.join("linked")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("home/link")).unwrap();
        let r = rehome(&d, me, me).unwrap();
        // home, .local, .lock, the symlink itself, then the root; the two
        // names of the hard-linked file are skipped.
        assert_eq!(r, Rehomed { moved: 5, linked: 2 });
        assert_eq!(rehome(&d, me + 1, me).unwrap(), Rehomed::default(), "another uid's entries stay");
        fs::remove_dir_all(&d).unwrap();
    }

    // Past the bound it stops before the root, which is what the next
    // launch looks at (counted as read, so a huge folder stops early).
    #[test]
    fn a_walk_past_its_bound_fails_before_the_root() {
        let d = tree("most");
        let me = fs::metadata(&d).unwrap().uid();
        let e = rehome_most(&d, me, me, 2).unwrap_err();
        assert!(e.to_string().contains("more than 2 entries"), "{e}");
        assert_eq!(rehome_most(&d, me, me, 4).unwrap().moved, 5, "home, .local, clock.toml, .lock, then the root");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn stray_owner_sees_only_other_uids() {
        let d = tree("stray");
        let me = fs::metadata(&d).unwrap().uid();
        assert_eq!(stray_owner(&d, me), None, "all mine");
        if me == 0 {
            // As root: one file two levels down left to an earlier uid.
            std::os::unix::fs::lchown(d.join("home/clock.toml"), Some(50001), Some(50001)).unwrap();
            assert_eq!(stray_owner(&d, 50006), Some(50001));
            assert_eq!(rehome(&d, 50001, 50006).unwrap().moved, 1);
            assert_eq!(fs::metadata(d.join("home/clock.toml")).unwrap().uid(), 50006);
        } else {
            assert_eq!(stray_owner(&d, me + 1), Some(me));
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_an_app_uid_of_no_other_app_is_taken_for_an_earlier_one() {
        let ok = |u, b| earlier_app_uid(u, 50_000, 65_000, b, "org.atrium.clock");
        assert!(ok(50_001, None));
        assert!(ok(50_001, Some("org.atrium.clock")));
        assert!(!ok(50_001, Some("org.atrium.mail")), "another app's");
        assert!(!ok(65_020, None), "_arca, a service");
        assert!(ok(65_000, None), "the window's last uid");
        assert!(!ok(65_001, None) && !ok(1_001, None) && !ok(49_999, None));
    }

    #[test]
    fn a_link_for_the_root_is_refused() {
        let d = tree("rootlink");
        let me = fs::metadata(&d).unwrap().uid();
        let l = d.with_extension("link");
        let _ = fs::remove_file(&l);
        std::os::unix::fs::symlink(&d, &l).unwrap();
        assert!(rehome(&l, me, me).is_err());
        fs::remove_file(&l).unwrap();
        fs::remove_dir_all(&d).unwrap();
    }
}
