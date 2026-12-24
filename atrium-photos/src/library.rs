//! The library (photos.md §3, §4): a walk of the persona's Pictures,
//! reconciled with the index Photos keeps in its own data.
//!
//! The walk opens every folder beneath the root with `O_NOFOLLOW`, relative
//! to the folder above, so a link is never followed, at most [`MAX_DEPTH`]
//! levels and [`MAX_PICTURES`] pictures. The index holds one record per
//! picture: its identity (PH-M4), size, change time and what the decoder
//! said of it. A record is kept only while the file at its path has the
//! same identity, size and change time; a record whose file is gone or
//! changed is dropped with its thumbnail (PH-M2), never moved to another
//! file.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};

/// The most pictures indexed; the rest are counted, newest first kept.
pub const MAX_PICTURES: usize = 200_000;
/// The deepest folder walked below the root.
pub const MAX_DEPTH: usize = 32;
/// The most entries read from one folder (a folder of more is cut, and said).
pub const MAX_ENTRIES: usize = 1_000_000;
/// The thumbnails' budget, in bytes (oldest-used first out).
pub const THUMB_BUDGET: u64 = 256 << 20;
/// The largest side of a thumbnail.
pub const THUMB_SIDE: u32 = 512;
/// The longest path kept, in bytes.
pub const MAX_PATH: usize = 4096;
/// The most bytes of the index read.
pub const MAX_INDEX_BYTES: u64 = 256 << 20;

/// The kinds of file shown, by name: the decoder decides what they are.
pub const KINDS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "svg"];

/// Who a file is (PH-M4): device, inode and birth time. A reused inode has
/// another birth time, so it is another file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub birth: i64,
}

impl Identity {
    /// The thumbnail's file name.
    pub fn thumb_name(&self) -> String {
        format!("{:x}-{:x}-{:x}.thumb", self.dev, self.ino, self.birth)
    }
}

/// A picture the walk found.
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
    /// Pictures past [`MAX_PICTURES`], folders past [`MAX_DEPTH`], names
    /// that aren't UTF-8 or are too long, links: counted, never followed.
    pub left_out: usize,
    /// Folders that couldn't be opened or read, with why.
    pub refused: Vec<(String, String)>,
}

/// The most entries read in the whole walk (folders and files of any kind).
pub const MAX_WALK_ENTRIES: usize = 2_000_000;

/// Walk `root`, an open folder. A folder waits on the stack as its parent's
/// descriptor and its name, and is opened only when its turn comes, so at
/// most [`MAX_DEPTH`] folders are open at once, however many are waiting.
pub fn walk(root: &impl AsFd) -> Walk {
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
                continue; // hidden: not a picture of the person's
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
                rustix::fs::FileType::RegularFile if is_picture(&n) => {
                    if w.found.len() >= MAX_PICTURES {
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

/// Open the picture `found` names, for the decoder (PH2-M2): each folder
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

/// Whether `name` is of a kind shown.
pub fn is_picture(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| KINDS.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

fn identity(st: &rustix::fs::Stat) -> Identity {
    #[cfg(target_os = "freebsd")]
    let birth = st.st_birthtime as i64;
    // Elsewhere (host tests) the change time stands in.
    #[cfg(not(target_os = "freebsd"))]
    let birth = st.st_ctime as i64;
    Identity { dev: st.st_dev as u64, ino: st.st_ino as u64, birth }
}

/// What the decoder said of a picture.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub width: u32,
    pub height: u32,
    /// EXIF's `YYYY:MM:DD HH:MM:SS`.
    pub taken: Option<String>,
    /// Whether `taken` is when it was taken, not when it was last changed.
    pub original: bool,
    /// EXIF's 1 to 8, 0 for none.
    pub orientation: u8,
    /// The decoder's words when it refused the picture (a grey tile).
    pub refused: Option<String>,
    /// The refusal came from a session that broke (a crash, a timeout),
    /// not from the decoder's own judgment: asked again at the next start.
    #[serde(default)]
    pub retry: bool,
}

/// One picture of the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub path: String,
    pub id: Identity,
    pub size: u64,
    pub mtime: i64,
    pub facts: Facts,
    /// Whether its thumbnail is in the thumbnail folder.
    pub thumb: bool,
    /// When its thumbnail was last shown (seconds): the thumbnails least
    /// lately shown go first when over budget (atime can't say, on noatime).
    #[serde(default)]
    pub last_shown: i64,
}

impl Record {
    /// When to sort it by: the date taken, else when it was changed, as
    /// `YYYY:MM:DD HH:MM:SS` so that both sort as text.
    pub fn when(&self) -> String {
        self.facts.taken.clone().unwrap_or_else(|| exif_time(self.mtime))
    }
}

/// `secs` since 1970 (UTC) as EXIF writes a time.
pub fn exif_time(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil from days (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}:{m:02}:{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// What a reconcile changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// Pictures new or changed since the last walk: to be decoded.
    pub to_decode: Vec<String>,
    /// Records dropped (file gone, or another file at the path now).
    pub dropped: usize,
    /// Thumbnails to remove, by file name.
    pub stale_thumbs: Vec<String>,
}

/// The index: records by path.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Index {
    pub records: BTreeMap<String, Record>,
}

impl Index {
    /// Make the index agree with what the walk found. A record stays only
    /// when its path, identity, size and change time all still hold; any
    /// other is dropped, with its thumbnail, and the file at that path (if
    /// any) is decoded afresh.
    pub fn reconcile(&mut self, walk: &Walk) -> Changes {
        let mut c = Changes::default();
        let mut found: BTreeMap<&str, &Found> = BTreeMap::new();
        for f in &walk.found {
            found.insert(f.path.as_str(), f);
        }
        let old = std::mem::take(&mut self.records);
        for (path, r) in old {
            match found.get(path.as_str()) {
                Some(f) if f.id == r.id && f.size == r.size && f.mtime == r.mtime => {
                    self.records.insert(path, r);
                }
                _ => {
                    c.dropped += 1;
                    if r.thumb {
                        c.stale_thumbs.push(r.id.thumb_name());
                    }
                }
            }
        }
        for f in &walk.found {
            if !self.records.contains_key(&f.path) {
                c.to_decode.push(f.path.clone());
            }
        }
        // Newest first: what the person most likely looks for.
        c.to_decode.sort_by_key(|p| std::cmp::Reverse(found.get(p.as_str()).map_or(0, |f| f.mtime)));
        c
    }

    /// Record what the decoder said of `found`.
    pub fn put(&mut self, found: &Found, facts: Facts, thumb: bool) {
        self.records.insert(found.path.clone(),
            Record { path: found.path.clone(), id: found.id, size: found.size, mtime: found.mtime, facts, thumb, last_shown: 0 });
    }

    /// Forget one picture (Photos' own Delete, after Files removed it):
    /// the thumbnail to remove, if it had one.
    pub fn forget(&mut self, path: &str) -> Option<String> {
        let r = self.records.remove(path)?;
        r.thumb.then(|| r.id.thumb_name())
    }

    /// The pictures by when, newest first.
    pub fn timeline(&self) -> Vec<&Record> {
        let mut v: Vec<&Record> = self.records.values().collect();
        v.sort_by(|a, b| b.when().cmp(&a.when()).then_with(|| a.path.cmp(&b.path)));
        v
    }

    /// Mark `path`'s thumbnail as shown at `now`.
    pub fn shown(&mut self, path: &str, now: i64) {
        if let Some(r) = self.records.get_mut(path) {
            r.last_shown = now;
        }
    }

    /// Keep the thumbnails under `budget` bytes: those least lately shown
    /// go first. `size_of` gives a thumbnail's size on disk. Returns the
    /// names to remove; their records then say `thumb: false`.
    pub fn trim_thumbs(&mut self, budget: u64, size_of: impl Fn(&str) -> u64) -> Vec<String> {
        let mut with: Vec<(i64, String, u64, String)> = self.records.values().filter(|r| r.thumb)
            .map(|r| { let n = r.id.thumb_name(); let len = size_of(&n); (r.last_shown, r.path.clone(), len, n) }).collect();
        let mut total: u64 = with.iter().map(|w| w.2).sum();
        with.sort();
        let mut gone = Vec::new();
        for (_, path, len, name) in with {
            if total <= budget {
                break;
            }
            total -= len;
            if let Some(r) = self.records.get_mut(&path) {
                r.thumb = false;
            }
            gone.push(name);
        }
        gone
    }

    /// Read the index at `path`: one JSON record a line. A line that
    /// doesn't parse is skipped (its picture is decoded again); a file
    /// that isn't there is an empty index.
    pub fn load(path: &Path) -> std::io::Result<Index> {
        // Read at most MAX_INDEX_BYTES: a larger file is cut there (the
        // pictures past the cut are decoded again).
        use std::io::Read;
        let mut text = String::new();
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Index::default()),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(MAX_INDEX_BYTES).read_to_end(&mut bytes)?;
        text.push_str(&String::from_utf8_lossy(&bytes));
        let mut ix = Index::default();
        for line in text.lines().take(MAX_PICTURES) {
            if let Ok(r) = serde_json::from_str::<Record>(line) {
                if r.path.len() <= MAX_PATH {
                    ix.records.insert(r.path.clone(), r);
                }
            }
        }
        Ok(ix)
    }

    /// Write the index to `path`, whole, by a new file renamed over it.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("new");
        let mut f = fs::File::create(&tmp)?;
        let mut buf = Vec::new();
        for r in self.records.values() {
            serde_json::to_writer(&mut buf, r).map_err(std::io::Error::other)?;
            buf.push(b'\n');
        }
        f.write_all(&buf)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    }
}

/// The thumbnails' folder, kept under [`THUMB_BUDGET`].
pub struct Thumbs {
    pub dir: PathBuf,
}

impl Thumbs {
    /// Remove the thumbnails named.
    pub fn remove(&self, names: &[String]) {
        for n in names {
            if valid_thumb_name(n) {
                let _ = fs::remove_file(self.dir.join(n));
            }
        }
    }
}

/// Only the names [`Identity::thumb_name`] makes.
pub fn valid_thumb_name(n: &str) -> bool {
    n.strip_suffix(".thumb").is_some_and(|s| {
        let p: Vec<&str> = s.split('-').collect();
        p.len() == 3 && p.iter().all(|x| !x.is_empty() && x.len() <= 16 && x.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(p: &Path) -> OwnedFd {
        rustix::fs::open(p, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap()
    }

    #[test]
    fn the_walk_finds_pictures_and_follows_no_link() {
        let t = tempfile::tempdir().unwrap();
        let (root, outside) = (t.path().join("Pictures"), t.path().join("private"));
        fs::create_dir_all(root.join("2024/July")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(root.join("a.jpg"), b"x").unwrap();
        fs::write(root.join("2024/July/b.PNG"), b"xy").unwrap();
        fs::write(root.join("notes.txt"), b"").unwrap();
        fs::write(root.join(".hidden.jpg"), b"").unwrap();
        fs::write(outside.join("secret.jpg"), b"").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret.jpg"), root.join("s.jpg")).unwrap();
        let w = walk(&open(&root));
        let paths: Vec<&str> = w.found.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["2024/July/b.PNG", "a.jpg"]);
        assert_eq!(w.left_out, 2, "the two links");
        assert_eq!(w.found[0].size, 2);
    }

    #[test]
    fn the_walk_stops_at_its_depth() {
        let t = tempfile::tempdir().unwrap();
        let mut p = t.path().to_path_buf();
        for i in 0..(MAX_DEPTH + 3) {
            p.push(format!("d{i}"));
        }
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("deep.jpg"), b"").unwrap();
        let mut q = t.path().to_path_buf();
        for i in 0..MAX_DEPTH {
            q.push(format!("d{i}"));
        }
        fs::write(q.join("ok.jpg"), b"").unwrap();
        let w = walk(&open(t.path()));
        assert_eq!(w.found.len(), 1);
        assert!(w.found[0].path.ends_with("ok.jpg"));
        assert_eq!(w.left_out, 1);
    }

    fn found(path: &str, ino: u64, size: u64, mtime: i64) -> Found {
        Found { path: path.into(), id: Identity { dev: 1, ino, birth: 7 }, size, mtime }
    }

    #[test]
    fn reconcile_keeps_only_what_still_holds_and_never_adopts() {
        let mut ix = Index::default();
        ix.put(&found("a.jpg", 10, 5, 100), Facts { width: 4, ..Facts::default() }, true);
        ix.put(&found("b.jpg", 11, 5, 100), Facts::default(), true);
        ix.put(&found("c.jpg", 12, 5, 100), Facts::default(), false);
        let mut w = Walk::default();
        w.found.push(found("a.jpg", 10, 5, 100)); // as it was
        // b.jpg: another file at the path now (a reused inode has another
        // birth time): dropped, decoded afresh.
        w.found.push(Found { id: Identity { dev: 1, ino: 11, birth: 8 }, ..found("b.jpg", 11, 5, 100) });
        // c.jpg: gone. d.jpg: new, newer than b.
        w.found.push(found("d.jpg", 13, 5, 200));
        let c = ix.reconcile(&w);
        assert_eq!(c.dropped, 2);
        assert_eq!(c.stale_thumbs, [Identity { dev: 1, ino: 11, birth: 7 }.thumb_name()]);
        assert_eq!(c.to_decode, ["d.jpg", "b.jpg"]);
        assert_eq!(ix.records.len(), 1);
        assert_eq!(ix.records["a.jpg"].facts.width, 4);
        // A changed file (same identity, new size) is decoded again too.
        let mut w2 = Walk::default();
        w2.found.push(found("a.jpg", 10, 6, 100));
        let c = ix.reconcile(&w2);
        assert_eq!((c.dropped, c.to_decode.len()), (1, 1));
    }

    #[test]
    fn the_index_saves_and_loads_and_skips_what_is_broken() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("index");
        let mut ix = Index::default();
        ix.put(&found("x/é.jpg", 1, 2, 3), Facts { taken: Some("2024:07:14 18:03:59".into()), original: true, ..Facts::default() }, false);
        ix.save(&p).unwrap();
        let mut text = fs::read_to_string(&p).unwrap();
        text.push_str("{not json\n");
        fs::write(&p, text).unwrap();
        assert_eq!(Index::load(&p).unwrap(), ix);
        assert!(Index::load(&t.path().join("none")).unwrap().records.is_empty());
    }

    #[test]
    fn the_timeline_is_newest_first_by_date_taken_else_changed() {
        let mut ix = Index::default();
        ix.put(&found("old.jpg", 1, 1, 0), Facts { taken: Some("2001:01:01 00:00:00".into()), ..Facts::default() }, false);
        ix.put(&found("new.jpg", 2, 1, 1_700_000_000), Facts::default(), false);
        let t: Vec<&str> = ix.timeline().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(t, ["new.jpg", "old.jpg"]);
        assert_eq!(exif_time(0), "1970:01:01 00:00:00");
        assert_eq!(exif_time(1_700_000_000), "2023:11:14 22:13:20");
    }

    #[test]
    fn thumbnails_least_lately_shown_go_first_and_only_their_names_are_removed() {
        let mut ix = Index::default();
        for i in 0..4u64 {
            ix.put(&found(&format!("{i}.jpg"), i, 1, 1), Facts::default(), true);
            ix.shown(&format!("{i}.jpg"), [30, 10, 40, 20][i as usize]);
        }
        let gone = ix.trim_thumbs(250, |_| 100);
        assert_eq!(gone, [Identity { dev: 1, ino: 1, birth: 7 }.thumb_name(), Identity { dev: 1, ino: 3, birth: 7 }.thumb_name()]);
        assert!(!ix.records["1.jpg"].thumb && !ix.records["3.jpg"].thumb && ix.records["0.jpg"].thumb);
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("index"), b"").unwrap();
        Thumbs { dir: t.path().to_path_buf() }.remove(&["../index".into(), "index".into()]);
        assert!(t.path().join("index").exists());
        assert!(valid_thumb_name("1-a-ff.thumb") && !valid_thumb_name("1-a-ff.png") && !valid_thumb_name("1-a.thumb") && !valid_thumb_name("../1-a-b.thumb"));
    }

    #[test]
    fn a_picture_is_opened_only_while_it_is_the_one_the_walk_saw() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("d")).unwrap();
        fs::write(t.path().join("d/a.jpg"), b"one").unwrap();
        let root = open(t.path());
        let w = walk(&root);
        let f = &w.found[0];
        assert!(open_found(&root, f).is_ok());
        // Swapped for another file after the walk: refused.
        // (The old one kept aside, so the new one has another inode.)
        fs::rename(t.path().join("d/a.jpg"), t.path().join("aside.jpg")).unwrap();
        fs::write(t.path().join("d/a.jpg"), b"two").unwrap();
        let e = open_found(&root, f).unwrap_err();
        assert!(e.to_string().contains("not the file"), "{e}");
        // A link on the way: refused.
        fs::rename(t.path().join("d"), t.path().join("e")).unwrap();
        std::os::unix::fs::symlink(t.path().join("e"), t.path().join("d")).unwrap();
        assert!(open_found(&root, f).is_err());
    }

    #[test]
    fn many_waiting_folders_hold_no_descriptors() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..3000 {
            fs::create_dir(t.path().join(format!("f{i}"))).unwrap();
        }
        fs::write(t.path().join("f2999/x.jpg"), b"").unwrap();
        // More waiting folders than a usual descriptor limit (1024): a walk
        // that held one open per waiting folder refused the rest.
        let w = walk(&open(t.path()));
        assert!(w.refused.is_empty(), "{:?}", &w.refused[..w.refused.len().min(3)]);
        assert_eq!(w.found.len(), 1);
    }
}
