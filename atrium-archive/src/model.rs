//! What the window shows of an archive (archive.md §4): its entries as
//! folders to go into, a path bar, and a selection. Built from the
//! decoder's list after every name has been through
//! [`names::parts`](atrium_archive_decode::names::parts); a refused name
//! is shown at the top with its reason and is never taken out.

use std::collections::{BTreeMap, BTreeSet};

use atrium_archive_decode::names;
use atrium_archive_decode::{Entry, Format, Kind};

/// A row at the current level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The name shown (one part, or a refused entry's whole name).
    pub name: String,
    pub folder: bool,
    /// Bytes of a file, or of everything under a folder.
    pub size: u64,
    pub packed: Option<u64>,
    pub mtime: Option<i64>,
    /// Items under a folder.
    pub items: usize,
    /// Why it won't be taken out, if it won't.
    pub refused: Option<String>,
}

/// The archive, as listed.
#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub format: Option<Format>,
    pub entries: Vec<Entry>,
    /// Each entry's checked parts, or why it was refused.
    parts: Vec<Result<Vec<String>, String>>,
    /// Why the list stopped early, if it did.
    pub stopped: Option<String>,
}

impl Listing {
    pub fn new(format: Format, entries: Vec<Entry>, stopped: Option<String>) -> Listing {
        let lone = matches!(format, Format::Gz | Format::Xz | Format::Zst | Format::Bz2);
        let parts = entries
            .iter()
            .map(|e| {
                if lone {
                    return Ok(Vec::new());
                }
                match e.kind {
                    Kind::Link => return Err("links aren't taken out".to_string()),
                    Kind::Other => return Err("it isn't a file or a folder".to_string()),
                    Kind::Sparse => return Err("sparse files aren't supported yet".to_string()),
                    _ => {}
                }
                names::parts(&e.name, format.backslash_separates()).map(|p| p.into_iter().map(String::from).collect()).map_err(|r| r.to_string())
            })
            .collect();
        Listing { format: Some(format), entries, parts, stopped }
    }

    /// How many entries were refused (a bad name, a path out of the
    /// folder): they are listed with why, and never written or opened.
    pub fn refused(&self) -> usize {
        self.parts.iter().filter(|p| p.is_err()).count()
    }

    /// Files and their bytes, and packed bytes where known.
    pub fn totals(&self) -> (usize, u64, u64) {
        let files = self.entries.iter().filter(|e| e.kind == Kind::File).count();
        let bytes = self.entries.iter().filter_map(|e| e.size).fold(0u64, u64::saturating_add);
        let packed = self.entries.iter().filter_map(|e| e.packed).fold(0u64, u64::saturating_add);
        (files, bytes, packed)
    }

    /// The rows inside folder `at` (parts from the top): folders first,
    /// then files, each in name order. At the top, refused entries come
    /// last, by their whole names.
    pub fn rows(&self, at: &[String]) -> Vec<Row> {
        let mut folders: BTreeMap<String, Row> = BTreeMap::new();
        let mut files: Vec<Row> = Vec::new();
        let mut refused = Vec::new();
        for (e, p) in self.entries.iter().zip(&self.parts) {
            let p = match p {
                Ok(p) => p,
                Err(why) => {
                    if at.is_empty() {
                        refused.push(Row { name: e.name.clone(), folder: false, size: e.size.unwrap_or(0), packed: e.packed, mtime: e.mtime, items: 0, refused: Some(why.clone()) });
                    }
                    continue;
                }
            };
            if p.len() <= at.len() || p[..at.len()] != *at {
                // A lone compressed file: one row at the top.
                if p.is_empty() && at.is_empty() {
                    files.push(Row { name: String::new(), folder: false, size: e.size.unwrap_or(0), packed: e.packed, mtime: e.mtime, items: 0, refused: None });
                }
                continue;
            }
            let name = &p[at.len()];
            let deeper = p.len() > at.len() + 1;
            if deeper || e.kind == Kind::Dir {
                let f = folders.entry(name.clone()).or_insert_with(|| Row { name: name.clone(), folder: true, size: 0, packed: None, mtime: None, items: 0, refused: None });
                if deeper {
                    f.items += 1;
                    f.size = f.size.saturating_add(e.size.unwrap_or(0));
                } else {
                    f.mtime = e.mtime;
                }
            } else {
                files.push(Row { name: name.clone(), folder: false, size: e.size.unwrap_or(0), packed: e.packed, mtime: e.mtime, items: 0, refused: None });
            }
        }
        files.sort_by(|a, b| natural(&a.name, &b.name));
        let mut out: Vec<Row> = folders.into_values().collect();
        out.sort_by(|a, b| natural(&a.name, &b.name));
        out.extend(files);
        out.extend(refused);
        out
    }

    /// The entries to take out for rows `names` chosen in folder `at`:
    /// each chosen file, and everything under each chosen folder. Refused
    /// entries are never picked. Rising, for one pass over a tarball.
    pub fn pick(&self, at: &[String], chosen: &BTreeSet<String>) -> Vec<u32> {
        let mut out = Vec::new();
        for (i, p) in self.parts.iter().enumerate() {
            let Ok(p) = p else { continue };
            if p.len() > at.len() && p[..at.len()] == *at && chosen.contains(&p[at.len()]) {
                if let Ok(i) = u32::try_from(i) {
                    out.push(i);
                }
            }
        }
        out
    }

    /// The index of file `name` in folder `at`, for opening it alone.
    pub fn file_at(&self, at: &[String], name: &str) -> Option<u32> {
        self.parts.iter().zip(&self.entries).position(|(p, e)| {
            e.kind == Kind::File && p.as_ref().is_ok_and(|p| p.len() == at.len() + 1 && p[..at.len()] == *at && p[at.len()] == name)
        }).and_then(|i| u32::try_from(i).ok())
    }
}

/// Names in the order people expect: case set aside, and runs of digits
/// compared as numbers (`file2` before `file10`).
pub fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (m, n) = (take(&mut x), take(&mut y));
                let (m, n) = (m.trim_start_matches('0'), n.trim_start_matches('0'));
                let o = m.len().cmp(&n.len()).then_with(|| m.cmp(n));
                if o.is_ne() {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                let o = c.to_lowercase().cmp(d.to_lowercase());
                if o.is_ne() {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Bytes as people read them: `512 bytes`, `1.5 KB`, `38 MB`.
pub fn size_words(n: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if n < 1000 {
        return format!("{n} bytes");
    }
    let mut v = n as f64 / 1000.0;
    let mut u = 0;
    while v >= 1000.0 && u + 1 < UNITS.len() {
        v /= 1000.0;
        u += 1;
    }
    if v < 10.0 { format!("{v:.1} {}", UNITS[u]) } else { format!("{v:.0} {}", UNITS[u]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, kind: Kind, size: u64) -> Entry {
        Entry { name: name.into(), kind, size: Some(size), packed: None, mode: 0o644, mtime: None, crc32: None, encrypted: false }
    }

    fn sample() -> Listing {
        Listing::new(Format::Tar, vec![
            e("./src/", Kind::Dir, 0),
            e("./src/main.rs", Kind::File, 10),
            e("./src/lib/a.rs", Kind::File, 5),
            e("README", Kind::File, 3),
            e("file10", Kind::File, 1),
            e("file2", Kind::File, 1),
            e("../evil", Kind::File, 1),
            e("lnk", Kind::Link, 0),
        ], None)
    }

    #[test]
    fn levels_folders_first_and_refused_at_the_top() {
        let l = sample();
        let top: Vec<(String, bool, bool)> = l.rows(&[]).into_iter().map(|r| (r.name, r.folder, r.refused.is_some())).collect();
        assert_eq!(top, [
            ("src".into(), true, false),
            ("file2".into(), false, false),
            ("file10".into(), false, false),
            ("README".into(), false, false),
            ("../evil".into(), false, true),
            ("lnk".into(), false, true),
        ]);
        let src = l.rows(&["src".into()]);
        assert_eq!(src.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["lib", "main.rs"]);
        assert_eq!(l.rows(&[])[0].items, 2, "a folder counts what's under it");
    }

    #[test]
    fn a_pick_takes_folders_whole_and_never_refused_ones() {
        let l = sample();
        let chosen: BTreeSet<String> = ["src".to_string(), "../evil".to_string(), "file2".to_string()].into();
        assert_eq!(l.pick(&[], &chosen), [0, 1, 2, 5]);
        assert_eq!(l.file_at(&["src".into(), "lib".into()], "a.rs"), Some(2));
        assert_eq!(l.file_at(&[], "src"), None, "a folder isn't a file");
    }

    #[test]
    fn a_lone_file_is_one_row() {
        let l = Listing::new(Format::Gz, vec![Entry { name: String::new(), kind: Kind::File, size: None, packed: Some(9), mode: 0o644, mtime: None, crc32: None, encrypted: false }], None);
        assert_eq!(l.rows(&[]).len(), 1);
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(size_words(512), "512 bytes");
        assert_eq!(size_words(1500), "1.5 KB");
        assert_eq!(size_words(38_000_000), "38 MB");
    }
}
