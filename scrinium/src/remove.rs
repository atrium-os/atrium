//! An app's ask to delete one of the person's files (limen picker
//! `Remove`, photos.md §13): Files finds the file itself, shows the person
//! what it found in a sheet of its own, and deletes only that file, only
//! on the person's press there.
//!
//! The file is reached from the place's root one folder at a time with
//! `O_DIRECTORY | O_NOFOLLOW`, so nothing outside the folder is reached
//! and no link is followed; it must be a plain file. What is shown (its
//! name, its folder, its size and date) comes from that walk, never from
//! the app. At the press the entry is looked at again, and is deleted
//! only while it is still the same file (device and inode).

use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{self as at, AtFlags, FileType, Mode, OFlags};

/// A file found for an ask, held until the person answers.
#[derive(Debug)]
pub struct Held {
    dir: OwnedFd,
    name: String,
    dev: u64,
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
    let st = at::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| format!("“{name}” is not in {folder}"))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(format!("“{name}” in {folder} is not a file"));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok(Held { dir, name: name.to_string(), dev: st.st_dev as u64, ino: st.st_ino as u64, size: st.st_size as u64, mtime: st.st_mtime as i64, folder })
}

/// Delete the held file, if the entry is still the one shown.
pub fn delete(h: &Held) -> Result<(), String> {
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
        assert!(outside.join("secret.txt").exists());
        assert!(std::fs::symlink_metadata(root.join("link.jpg")).is_ok());
    }
}
