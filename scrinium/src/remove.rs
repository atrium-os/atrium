//! An app's ask to delete one of the person's files (limen picker
//! `Remove`, photos.md §13): Files finds the file itself, shows the person
//! what it found in a sheet of its own, and deletes only that file, only
//! on the person's press there.
//!
//! The file is reached from the place's root one folder at a time with
//! `O_DIRECTORY | O_NOFOLLOW`, so nothing outside the folder is reached
//! and no link is followed; it is opened (`O_NOFOLLOW | O_NONBLOCK`, never
//! read) and must be a plain file. What is shown (its name, its folder,
//! its size and date) comes from that, never from the app. At the press
//! the name is removed only while it still names that open file:
//! FreeBSD's `funlinkat`, elsewhere a fresh look at device and inode.

use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{self as at, FileType, Mode, OFlags};

/// A file found for an ask, held until the person answers.
#[derive(Debug)]
pub struct Held {
    dir: OwnedFd,
    /// The file itself, open but never read: what the name must still be.
    #[cfg_attr(not(target_os = "freebsd"), allow(dead_code))]
    file: OwnedFd,
    name: String,
    #[cfg_attr(target_os = "freebsd", allow(dead_code))]
    dev: u64,
    #[cfg_attr(target_os = "freebsd", allow(dead_code))]
    ino: u64,
    pub size: u64,
    pub mtime: i64,
    /// The folder as the person sees it ("Pictures › 2024 › July").
    pub folder: String,
}

impl Held {
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Find `name` in `at` below `root` (the place `label`). Each part must
/// be a name, not `.`, `..` or empty (limen's `below_folder` checks the
/// wire; this checks again).
pub fn find(root: &Path, label: &str, at: &[String], name: &str) -> Result<Held, String> {
    let plain = |n: &str| !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.contains('\0');
    if !plain(name) || !at.iter().all(|p| plain(p)) {
        return Err("Not a file's name".into());
    }
    let mut dir = at::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
        .map_err(|e| format!("{label} can't be opened ({e})"))?;
    let mut folder = label.to_string();
    for p in at {
        dir = at::openat(&dir, p.as_str(), OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())
            .map_err(|_| format!("There is no folder “{p}” in {folder}"))?;
        folder.push_str(" › ");
        folder.push_str(p);
    }
    let file = at::openat(&dir, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty())
        .map_err(|_| format!("“{name}” is not a file in {folder}"))?;
    let st = at::fstat(&file).map_err(|_| format!("“{name}” is not a file in {folder}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("“{name}” in {folder} is not a file"));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(Held { dir, file, name: name.to_string(), dev: st.st_dev as u64, ino: st.st_ino as u64, size: st.st_size as u64, mtime: st.st_mtime as i64, folder })
}

/// Delete the held file, if its name still names it.
pub fn delete(h: &Held) -> Result<(), String> {
    #[cfg(target_os = "freebsd")]
    {
        use std::os::fd::AsRawFd;
        extern "C" {
            fn funlinkat(dfd: libc::c_int, path: *const libc::c_char, fd: libc::c_int, flag: libc::c_int) -> libc::c_int;
        }
        let name = std::ffi::CString::new(h.name.as_str()).map_err(|_| "Not a file's name".to_string())?;
        // SAFETY: both descriptors are open and owned by `h` for the call,
        // and `name` is a NUL-terminated string that outlives it.
        let r = unsafe { funlinkat(h.dir.as_raw_fd(), name.as_ptr(), h.file.as_raw_fd(), 0) };
        if r == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EDEADLK) => format!("“{}” in {} changed since you were asked; nothing was deleted", h.name, h.folder),
            Some(libc::ENOENT) => format!("“{}” is not in {} any more", h.name, h.folder),
            _ => format!("Couldn't delete “{}”: {e}", h.name),
        });
    }
    #[cfg(not(target_os = "freebsd"))]
    delete_by_look(h)
}

/// Where there is no `funlinkat`: a fresh look at the entry, then unlink.
#[cfg(not(target_os = "freebsd"))]
fn delete_by_look(h: &Held) -> Result<(), String> {
    use rustix::fs::AtFlags;
    let st = at::statat(&h.dir, h.name.as_str(), AtFlags::SYMLINK_NOFOLLOW).map_err(|_| format!("“{}” is not in {} any more", h.name, h.folder))?;
    #[allow(clippy::unnecessary_cast)]
    let same = st.st_dev as u64 == h.dev && st.st_ino as u64 == h.ino && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile;
    if !same {
        return Err(format!("“{}” in {} changed since you were asked; nothing was deleted", h.name, h.folder));
    }
    at::unlinkat(&h.dir, h.name.as_str(), AtFlags::empty()).map_err(|e| format!("Couldn't delete “{}”: {e}", h.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(std::path::PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let d = std::env::temp_dir().join(format!("scrinium-remove-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_below_the_folder_is_found_and_deleted_only_while_it_is_the_same() {
        let t = Tmp::new("same");
        let root = t.path().join("Pictures");
        std::fs::create_dir_all(root.join("2024/July")).unwrap();
        std::fs::write(root.join("2024/July/a.jpg"), b"abc").unwrap();
        let h = find(&root, "Pictures", &["2024".into(), "July".into()], "a.jpg").unwrap();
        assert_eq!((h.size, h.folder.as_str(), h.name()), (3, "Pictures › 2024 › July", "a.jpg"));
        delete(&h).unwrap();
        assert!(!root.join("2024/July/a.jpg").exists());
        assert!(delete(&h).is_err(), "gone");

        // Swapped for another file after the sheet came up: kept.
        std::fs::write(root.join("b.jpg"), b"b").unwrap();
        let h = find(&root, "Pictures", &[], "b.jpg").unwrap();
        std::fs::rename(root.join("b.jpg"), root.join("keep.jpg")).unwrap();
        std::fs::write(root.join("b.jpg"), b"other").unwrap();
        assert!(delete(&h).unwrap_err().contains("changed"));
        assert!(root.join("b.jpg").exists() && root.join("keep.jpg").exists());
    }

    #[test]
    fn nothing_outside_the_folder_and_no_link_folder_or_odd_name() {
        let t = Tmp::new("outside");
        let (root, outside) = (t.path().join("Pictures"), t.path().join("Documents"));
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("docs")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link.jpg")).unwrap();
        for (at, name) in [(vec!["docs"], "secret.txt"), (vec![".."], "Documents"), (vec![], "link.jpg"), (vec![], "sub"), (vec![], ".."), (vec!["sub/.."], "x"), (vec![], "a/b")] {
            let at: Vec<String> = at.iter().map(|s: &&str| s.to_string()).collect();
            assert!(find(&root, "Pictures", &at, name).is_err(), "{at:?} {name}");
        }
        // A FIFO by a picture's name is refused, not waited on.
        let fifo = std::ffi::CString::new(root.join("pipe.jpg").to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(find(&root, "Pictures", &[], "pipe.jpg").is_err());
        assert!(outside.join("secret.txt").exists());
        assert!(std::fs::symlink_metadata(root.join("link.jpg")).is_ok());
    }
}
