//! The `photos` command (photos.md §2.5), in Photos' own console. It reads
//! and clears Photos' own data only (the index and the thumbnails); the
//! pictures themselves are the window's to walk, through the read-only
//! mount the console doesn't have.
//!
//!   photos list [YYYY-MM]   every picture the index knows, newest first
//!   photos show ID          one picture: its path, date and size
//!   photos thumbs --rebuild clear the thumbnails and the index
//!
//! An ID is the thumbnail's name without `.thumb`: the file's device,
//! inode and birth time, so it stays the same while the file does.

use std::io::Write;
use std::path::Path;

use crate::library::{valid_thumb_name, Index, Record, ThumbName, Thumbs};
use crate::names;

pub const USAGE: &str = "usage: photos list [YYYY-MM] | photos show ID | photos thumbs --rebuild";

/// What a run did: its exit status and what to say on stderr.
pub struct Done {
    pub status: i32,
    pub said: String,
}

fn fail(said: impl Into<String>) -> Done {
    Done { status: 1, said: said.into() }
}

/// A record's ID.
pub fn id(r: &Record) -> String {
    r.id.thumb_name().trim_end_matches(".thumb").to_string()
}

/// A path's names made safe to show, each one (PH-L2).
fn shown_path(p: &str) -> String {
    p.split('/').map(names::shown).collect::<Vec<_>>().join("/")
}

/// Where the date came from.
fn said(r: &Record) -> &'static str {
    match (r.facts.taken.is_some(), r.facts.original) {
        (true, true) => "taken",
        (true, false) => "changed",
        _ => "added",
    }
}

/// `YYYY:MM:DD HH:MM:SS` as `YYYY-MM-DD HH:MM`. The date may be the
/// picture's own text (EXIF), so it is shown by the same rule as names.
fn when(r: &Record) -> String {
    let w = r.when();
    names::shown(&format!("{} {}", w.get(..10).unwrap_or("").replace(':', "-"), w.get(11..16).unwrap_or("")))
}

pub fn run(args: &[String], data: &Path, out: &mut dyn Write) -> Done {
    let index_path = data.join("index");
    let thumbs = Thumbs { dir: data.join("thumbs") };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["list"] | ["list", _] => {
            let month = args.get(1).copied();
            if let Some(m) = month {
                let ok = m.len() == 7 && m.as_bytes()[4] == b'-' && m.bytes().enumerate().all(|(i, b)| i == 4 || b.is_ascii_digit());
                if !ok {
                    return fail(format!("a month is YYYY-MM, not {}\n{USAGE}", names::shown(m)));
                }
            }
            let ix = match Index::load(&index_path) {
                Ok(ix) => ix,
                Err(e) => return fail(format!("the index: {e}")),
            };
            for r in ix.timeline() {
                let w = when(r);
                if month.is_some_and(|m| !w.starts_with(m)) {
                    continue;
                }
                let refused = if r.facts.refused.is_some() { "\t(not a picture the decoder shows)" } else { "" };
                if writeln!(out, "{}\t{w} {}\t{}{refused}", id(r), said(r), shown_path(&r.path)).is_err() {
                    return fail("output closed");
                }
            }
            Done { status: 0, said: String::new() }
        }
        ["show", want] => {
            if !valid_thumb_name(&format!("{want}.thumb")) {
                return fail(format!("{} is not a picture's ID (photos list shows them)", names::shown(want)));
            }
            let ix = match Index::load(&index_path) {
                Ok(ix) => ix,
                Err(e) => return fail(format!("the index: {e}")),
            };
            let Some(r) = ix.records.values().find(|r| id(r) == *want) else {
                return fail(format!("no picture {want} (photos list shows them)"));
            };
            let mut text = format!("{}\n{} {}\n", shown_path(&r.path), said(r), when(r));
            if r.facts.width > 0 {
                text.push_str(&format!("{} × {} pixels, {} bytes\n", r.facts.width, r.facts.height, r.size));
            } else {
                text.push_str(&format!("{} bytes\n", r.size));
            }
            if let Some(why) = &r.facts.refused {
                text.push_str(&format!("the decoder says: {}\n", atrium_image::clean_words(why)));
            }
            match out.write_all(text.as_bytes()) {
                Ok(()) => Done { status: 0, said: String::new() },
                Err(_) => fail("output closed"),
            }
        }
        ["thumbs", "--rebuild"] => {
            let names: Vec<String> = std::fs::read_dir(&thumbs.dir)
                .map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
                .unwrap_or_default();
            let n = names.iter().filter(|n| valid_thumb_name(n)).count();
            thumbs.remove(&names);
            if let Err(e) = std::fs::remove_file(&index_path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return fail(format!("the index: {e}"));
                }
            }
            Done { status: 0, said: format!("{n} thumbnails and the index cleared; Photos makes them again when it next opens") }
        }
        ["albums", ..] | ["album", ..] => fail("albums aren't built yet"),
        _ => fail(USAGE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{Facts, Found, Identity};

    fn put(ix: &mut Index, path: &str, ino: u64, taken: Option<&str>, refused: bool) {
        let f = Found { path: path.into(), id: Identity { dev: 1, ino, birth: 7 }, size: 10, mtime: 0 };
        ix.put(&f, Facts { width: 40, height: 30, taken: taken.map(String::from), original: true, refused: refused.then(|| "no".into()), ..Facts::default() }, !refused);
    }

    fn go(data: &Path, args: &[&str]) -> (i32, String, String) {
        let mut out = Vec::new();
        let d = run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>(), data, &mut out);
        (d.status, String::from_utf8(out).unwrap(), d.said)
    }

    #[test]
    fn list_show_and_rebuild() {
        let t = tempfile::tempdir().unwrap();
        let mut ix = Index::default();
        put(&mut ix, "2024/a\u{202e}gpj.exe.jpg", 0xa, Some("2024:07:14 10:02:00"), false);
        put(&mut ix, "b.png", 0xb, Some("2023:01:02 03:04:05"), true);
        ix.save(&t.path().join("index")).unwrap();
        std::fs::create_dir_all(t.path().join("thumbs")).unwrap();
        std::fs::write(t.path().join("thumbs/1-a-7.thumb"), b"x").unwrap();
        std::fs::write(t.path().join("thumbs/keep.txt"), b"x").unwrap();

        let (s, out, _) = go(t.path(), &["list"]);
        assert_eq!(s, 0);
        assert_eq!(out, "1-a-7\t2024-07-14 10:02 taken\t2024/agpj.exe.jpg\n1-b-7\t2023-01-02 03:04 taken\tb.png\t(not a picture the decoder shows)\n");
        assert_eq!(go(t.path(), &["list", "2023-01"]).1.lines().count(), 1);
        assert_eq!(go(t.path(), &["list", "2023-1"]).0, 1);

        let (s, out, _) = go(t.path(), &["show", "1-b-7"]);
        assert_eq!(s, 0);
        assert!(out.contains("b.png\ntaken 2023-01-02 03:04\n40 × 30 pixels, 10 bytes\nthe decoder says: no"), "{out}");
        assert_eq!(go(t.path(), &["show", "../index"]).0, 1);
        assert_eq!(go(t.path(), &["show", "1-c-7"]).0, 1);

        let (s, _, said) = go(t.path(), &["thumbs", "--rebuild"]);
        assert_eq!(s, 0);
        assert!(said.starts_with("1 thumbnails"), "{said}");
        assert!(!t.path().join("index").exists() && !t.path().join("thumbs/1-a-7.thumb").exists());
        assert!(t.path().join("thumbs/keep.txt").exists(), "only thumbnails' names");
        assert_eq!(go(t.path(), &["list"]), (0, String::new(), String::new()));
        assert_eq!(go(t.path(), &["albums"]).0, 1);
        assert_eq!(go(t.path(), &[]).0, 1);
    }

    /// A name or a date can't drive the terminal (P4-L1): no ESC, no C1
    /// controls, no BEL reach the output.
    #[test]
    fn names_and_dates_reach_the_terminal_without_controls() {
        let t = tempfile::tempdir().unwrap();
        let mut ix = Index::default();
        put(&mut ix, "x\x1b]52;c;aGk=\x07y\u{9b}2J.jpg", 0xa, Some("20\x1b[2J24:07:14 10:02:00"), false);
        ix.save(&t.path().join("index")).unwrap();
        let (s, list, _) = go(t.path(), &["list"]);
        let (_, show, _) = go(t.path(), &["show", "1-a-7"]);
        assert_eq!(s, 0);
        for out in [&list, &show] {
            assert!(!out.chars().any(|c| c != '\n' && c != '\t' && c.is_control()), "{out:?}");
            assert!(out.contains("x]52;c;aGk=y2J.jpg"), "{out:?}");
        }
    }
}
