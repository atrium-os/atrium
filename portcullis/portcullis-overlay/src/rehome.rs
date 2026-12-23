//! An app's overlay after its uid changed (homes.md §2): what the old uid
//! made there becomes the new uid's, so the app can read its own data.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The most entries one rehome walks. An overlay holds the app's own
/// files; past this it stops and says so rather than run unbounded.
pub const MOST: usize = 1_000_000;

/// What [`rehome`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rehomed {
    /// Entries given to the new uid.
    pub moved: usize,
    /// Regular files of the old uid with more than one link, left as they
    /// are: a hard link could be another person's file under a name the
    /// app made, and chowning it would hand that file to the app.
    pub linked: usize,
}

/// Give every entry under `dir` (and `dir`) owned by `old` to `new`, uid
/// and gid. Walks without following links, never leaves `dir`'s file
/// system, touches nothing another uid owns, and skips hard-linked files.
/// Errors on the first entry it can't read or change, or past [`MOST`].
pub fn rehome(dir: &Path, old: u32, new: u32) -> io::Result<Rehomed> {
    let top = fs::symlink_metadata(dir)?;
    if !top.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a directory"));
    }
    let dev = top.dev();
    let mut done = Rehomed::default();
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        seen += 1;
        if seen > MOST {
            return Err(io::Error::other(format!("more than {MOST} entries")));
        }
        let m = fs::symlink_metadata(&p)?;
        if m.dev() != dev {
            continue;
        }
        if m.is_dir() {
            for e in fs::read_dir(&p)? {
                stack.push(e?.path());
            }
        }
        if m.uid() != old {
            continue;
        }
        if m.is_file() && m.nlink() > 1 {
            done.linked += 1;
            continue;
        }
        std::os::unix::fs::lchown(&p, Some(new), Some(new))?;
        done.moved += 1;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Runs as an unprivileged user too: "old" and "new" are both this
    // uid, so the walk's choices are what is checked, by counts.
    #[test]
    fn the_old_uids_entries_move_and_hard_links_stay() {
        let d = std::env::temp_dir().join(format!("rehome-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("home/.local")).unwrap();
        let me = fs::metadata(&d).unwrap().uid();
        fs::write(d.join("home/clock.toml"), b"x").unwrap();
        fs::write(d.join("home/.lock"), b"").unwrap();
        fs::hard_link(d.join("home/clock.toml"), d.join("linked")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("home/link")).unwrap();
        let r = rehome(&d, me, me).unwrap();
        // d, home, .local, .lock, the symlink itself; the two names of
        // the hard-linked file are skipped.
        assert_eq!(r, Rehomed { moved: 5, linked: 2 });
        assert_eq!(rehome(&d, me + 1, me).unwrap(), Rehomed::default(), "another uid's entries stay");
        fs::remove_dir_all(&d).unwrap();
    }
}
