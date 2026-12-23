//! Taking entries out (archive.md §5) through the real decoder, and
//! through a lying one.

use std::fs;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use atrium_archive::extract::{Target, extract, Job, Outcome, Source};
use atrium_archive::{Answer, Ask, Entry, Format, Kind};
use atrium_archive_decode::decode::Decoder;

struct Local(Decoder);

impl Source for Local {
    fn read(&mut self, index: u32, at: u64) -> Result<(Vec<u8>, bool), String> {
        match self.0.call(Ask::Read { index, at }, None)? {
            Answer::Bytes { data, end } => Ok((data, end)),
            a => Err(format!("{a:?}")),
        }
    }
}

fn opened(bytes: &[u8]) -> (Local, Format, Vec<Entry>) {
    let mut f = tempfile::tempfile().unwrap();
    f.write_all(bytes).unwrap();
    let mut d = Decoder::default();
    let Ok(Answer::Opened { format }) = d.call(Ask::Open, Some(f)) else { panic!("open") };
    let Ok(Answer::Page { entries, next: None, .. }) = d.call(Ask::List { from: 0 }, None) else { panic!("list") };
    (Local(d), format, entries)
}

fn run(dest: &Path, name: &str, bytes: &[u8]) -> Outcome {
    let (mut src, format, entries) = opened(bytes);
    let dir = fs::File::open(dest).unwrap();
    let job = Job { archive_name: name, archive_len: bytes.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::NewFolderIn };
    extract(dir.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap()
}

fn header(name: &[u8], kind: tar::EntryType, size: u64, mode: u32) -> tar::Header {
    let mut h = tar::Header::new_ustar();
    let old = h.as_old_mut();
    old.name = [0; 100];
    old.name[..name.len()].copy_from_slice(name);
    h.set_entry_type(kind);
    h.set_size(size);
    h.set_mode(mode);
    h.set_mtime(1_700_000_000);
    h.set_cksum();
    h
}

fn tarball(entries: &[(&str, tar::EntryType, &[u8], u32)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, data, mode) in entries {
        let mut h = header(name.as_bytes(), *kind, data.len() as u64, *mode);
        if *kind == tar::EntryType::Symlink {
            h.set_link_name("/").unwrap();
            h.set_cksum();
        }
        b.append(&h, *data).unwrap();
    }
    b.into_inner().unwrap()
}

/// Every path under `root`, relative, sorted.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, at: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(at).unwrap() {
            let p = e.unwrap().path();
            out.push(p.strip_prefix(root).unwrap().to_string_lossy().into_owned());
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                walk(root, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn a_tarball_comes_out_in_a_new_folder_with_hostile_names_left_out() {
    use tar::EntryType::{Directory as D, Regular as F, Symlink as L};
    let t = tarball(&[
        ("./docs/", D, b"", 0o777),
        ("./docs/a.txt", F, b"hello", 0o4777),
        ("../evil", F, b"x", 0o644),
        ("/etc/evil", F, b"x", 0o644),
        ("lnk", L, b"", 0o777),
        ("lnk/through", F, b"not via the link", 0o644),
        ("a", F, b"file a", 0o644),
        ("a/b", F, b"under a", 0o644),
        ("docs/a.txt", F, b"again", 0o600),
        ("tool", F, b"#!", 0o700),
        ("gpj\u{202E}.exe", F, b"x", 0o644),
        ("two\u{2028}lines", F, b"x", 0o644),
    ]);
    let dest = tempfile::tempdir().unwrap();
    fs::create_dir(dest.path().join("sample")).unwrap();
    let o = run(dest.path(), "sample.tar", &t);
    assert_eq!(o.folder, "sample 2", "never into what's there");
    assert_eq!(o.stopped, None);
    assert!(o.unfinished.is_empty(), "{:?}", o.unfinished);
    let skipped: Vec<&str> = o.skipped.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(skipped, ["../evil", "/etc/evil", "lnk"]);
    let root = dest.path().join("sample 2");
    assert_eq!(tree(&root), ["a", "a 2", "a 2/b", "docs", "docs/a 2.txt", "docs/a.txt", "gpj_.exe", "lnk", "lnk/through", "tool", "two_lines"]);
    assert_eq!(fs::read(root.join("docs/a.txt")).unwrap(), b"hello");
    assert_eq!(fs::read(root.join("docs/a 2.txt")).unwrap(), b"again", "a repeated name gets a number");
    assert_eq!(fs::read(root.join("a 2/b")).unwrap(), b"under a", "a file named like the folder: the folder moves (AR-L3)");
    assert!(fs::symlink_metadata(root.join("lnk")).unwrap().is_dir(), "the link was never made, so lnk/ is a plain folder");
    let mode = |p: &str| fs::metadata(root.join(p)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode("docs/a.txt"), 0o755, "setuid and group/other write go (AR-L2)");
    assert_eq!(mode("docs/a 2.txt"), 0o644);
    assert_eq!(mode("tool"), 0o755);
    assert_eq!(fs::metadata(root.join("a")).unwrap().mtime(), 1_700_000_000);
    assert!(!dest.path().join("evil").exists() && !Path::new("/etc/evil").exists());
    assert_eq!((o.files, o.folders), (8, 1));
}

#[test]
fn a_zip_comes_out_with_its_checksums_held() {
    use zip::write::SimpleFileOptions;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opt = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    w.start_file("dir\\inner.txt", opt).unwrap();
    w.write_all(b"inner").unwrap();
    w.start_file("..\\..\\up.txt", opt).unwrap();
    w.write_all(b"up").unwrap();
    let bytes = w.finish().unwrap().into_inner();
    let dest = tempfile::tempdir().unwrap();
    let o = run(dest.path(), "Pack.zip", &bytes);
    assert_eq!(o.folder, "Pack");
    assert_eq!(tree(&dest.path().join("Pack")), ["dir", "dir/inner.txt"]);
    assert_eq!(o.skipped.len(), 1);
}

/// A decoder that lies about the bytes.
struct Lying(Vec<u8>);

impl Source for Lying {
    fn read(&mut self, _index: u32, at: u64) -> Result<(Vec<u8>, bool), String> {
        Ok((self.0[usize::try_from(at).unwrap().min(self.0.len())..].to_vec(), true))
    }
}

fn lied(entry: Entry, bytes: &[u8], at_most: Option<u64>) -> (tempfile::TempDir, Outcome) {
    let dest = tempfile::tempdir().unwrap();
    let dir = fs::File::open(dest.path()).unwrap();
    let entries = [entry];
    let job = Job { archive_name: "x.zip", archive_len: 100, format: Format::Zip, entries: &entries, pick: None, at_most, keep_free: 0, into: Target::NewFolderIn };
    let o = extract(dir.as_fd(), &job, &mut Lying(bytes.to_vec()), &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    (dest, o)
}

fn entry(name: &str, size: u64, crc: u32) -> Entry {
    Entry { name: name.into(), kind: Kind::File, size: Some(size), packed: None, mode: 0o644, mtime: None, crc32: Some(crc), encrypted: false }
}

#[test]
fn nothing_half_written_is_left_behind() {
    let crc = crc32fast::hash(b"hello");
    // Right length, wrong bytes: the app's own CRC catches it.
    let (d, o) = lied(entry("f.txt", 5, crc), b"hellp", None);
    assert_eq!(o.unfinished.len(), 1, "{o:?}");
    assert!(o.unfinished[0].1.contains("checksum"));
    assert!(tree(&d.path().join("x")).is_empty(), "no placeholder, no part file");
    // Short: an entry that says 5 bytes and ends at 3.
    let (d, o) = lied(entry("f.txt", 5, crc), b"hel", None);
    assert!(o.unfinished[0].1.contains("cut short"), "{o:?}");
    assert!(tree(&d.path().join("x")).is_empty());
    // Long.
    let (_, o) = lied(entry("f.txt", 5, crc), b"hello world", None);
    assert!(o.unfinished[0].1.contains("longer"), "{o:?}");
    // Over the room the job has.
    let (d, o) = lied(entry("f.txt", 5, crc), b"hello", Some(4));
    assert!(o.stopped.is_some(), "{o:?}");
    assert!(tree(&d.path().join("x")).is_empty());
    // And the honest one lands.
    let (d, o) = lied(entry("f.txt", 5, crc), b"hello", None);
    assert_eq!(o.files, 1);
    assert_eq!(tree(&d.path().join("x")), ["f.txt"]);
}

#[test]
fn cancel_stops_between_items() {
    let t = tarball(&[("one", tar::EntryType::Regular, b"1", 0o644), ("two", tar::EntryType::Regular, b"2", 0o644)]);
    let (mut src, format, entries) = opened(&t);
    let dest = tempfile::tempdir().unwrap();
    let dir = fs::File::open(dest.path()).unwrap();
    let job = Job { archive_name: "c.tar", archive_len: t.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::NewFolderIn };
    let cancel = AtomicBool::new(false);
    let o = extract(dir.as_fd(), &job, &mut src, &cancel, &mut |_, done| {
        if done == 1 {
            cancel.store(true, Ordering::Relaxed);
        }
    })
    .unwrap();
    assert_eq!(o.stopped.as_deref(), Some("Cancelled"));
    assert_eq!(tree(&dest.path().join("c")), ["one"]);
}

#[test]
fn a_pick_takes_only_those() {
    let t = tarball(&[("one", tar::EntryType::Regular, b"1", 0o644), ("two", tar::EntryType::Regular, b"2", 0o644), ("three", tar::EntryType::Regular, b"3", 0o644)]);
    let (mut src, format, entries) = opened(&t);
    let dest = tempfile::tempdir().unwrap();
    let dir = fs::File::open(dest.path()).unwrap();
    let job = Job { archive_name: "p.tar", archive_len: t.len() as u64, format, entries: &entries, pick: Some(&[0, 2, 9]), at_most: None, keep_free: 0, into: Target::NewFolderIn };
    let o = extract(dir.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!(o.files, 2);
    assert_eq!(o.skipped, [("item 9".to_string(), "it isn't in the archive".to_string())], "never dropped silently (A1-L5)");
    assert_eq!(tree(&dest.path().join("p")), ["one", "three"]);
}

#[test]
fn a_lone_compressed_file_comes_out_as_one_new_file() {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b"notes").unwrap();
    let g = e.finish().unwrap();
    let dest = tempfile::tempdir().unwrap();
    fs::write(dest.path().join("notes.txt"), b"mine").unwrap();
    let o = run(dest.path(), "notes.txt.gz", &g);
    assert_eq!(o.folder, "notes 2.txt", "never over what's there");
    assert_eq!(fs::read(dest.path().join("notes.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(dest.path().join("notes 2.txt")).unwrap(), b"notes");
}

#[test]
fn into_the_pickers_new_folder_and_new_file() {
    // A folder the picker made: everything goes straight in, no folder in it.
    let t = tarball(&[("one", tar::EntryType::Regular, b"1", 0o644), ("d/two", tar::EntryType::Regular, b"2", 0o644)]);
    let (mut src, format, entries) = opened(&t);
    let dest = tempfile::tempdir().unwrap();
    let dir = fs::File::open(dest.path()).unwrap();
    let job = Job { archive_name: "p.tar", archive_len: t.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::Folder };
    let o = extract(dir.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!((o.files, o.folder.as_str()), (2, ""));
    assert_eq!(tree(dest.path()), ["d", "d/two", "one"]);

    // A lone compressed file into the file the picker made.
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(b"notes").unwrap();
    let g = e.finish().unwrap();
    let (mut src, format, entries) = opened(&g);
    let out = tempfile::tempfile().unwrap();
    let job = Job { archive_name: "notes.txt.gz", archive_len: g.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::File };
    let o = extract(out.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!((o.files, o.bytes), (1, 5));
    assert_eq!(fs::read(format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&out))).unwrap(), b"notes");
    // Over its room: the file is left empty, not half there.
    let (mut src, ..) = opened(&g);
    let job = Job { at_most: Some(3), ..job };
    let o = extract(out.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!(o.files, 0);
    assert_eq!(out.metadata().unwrap().len(), 0);
    // A tarball has no one file to go into.
    let (mut src, format, entries) = opened(&t);
    let job = Job { archive_name: "p.tar", archive_len: t.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::File };
    assert!(extract(out.as_fd(), &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).is_err());
}

/// The picker's side as a test sees it: every step recorded, made in a
/// folder this process holds, and a name that is taken refused.
struct Steps {
    inner: atrium_archive::extract::Local,
    said: Vec<String>,
}

impl atrium_archive::extract::Maker for Steps {
    fn folder(&mut self, at: &[String], name: &str) -> Result<(), atrium_archive::extract::Refused> {
        self.said.push(format!("folder {}/{name}", at.join("/")));
        self.inner.folder(at, name)
    }
    fn part(&mut self, at: &[String], part: &str, exec: bool) -> Result<std::os::fd::OwnedFd, atrium_archive::extract::Refused> {
        assert!(limen::picker::is_part_name(part), "{part}");
        self.said.push(format!("part {}{}", at.join("/"), if exec { " exec" } else { "" }));
        self.inner.part(at, part, exec)
    }
    fn place(&mut self, at: &[String], part: &str, name: &str) -> Result<(), atrium_archive::extract::Refused> {
        self.said.push(format!("place {}/{name}", at.join("/")));
        self.inner.place(at, part, name)
    }
    fn discard(&mut self, at: &[String], part: &str) {
        self.said.push(format!("discard {}", at.join("/")));
        self.inner.discard(at, part)
    }
    fn space(&self) -> Option<(u64, u64)> {
        Some((u64::MAX, u64::MAX))
    }
}

#[test]
fn through_the_pickers_steps_each_file_is_a_part_then_a_name() {
    use atrium_archive::extract::extract_into;
    type Held = atrium_archive::extract::Local;
    let t = tarball(&[
        ("one", tar::EntryType::Regular, b"1", 0o644),
        ("d/two", tar::EntryType::Regular, b"2", 0o4755),
        ("../out", tar::EntryType::Regular, b"x", 0o644),
        ("ln", tar::EntryType::Symlink, b"", 0o777),
        ("inv\u{202E}fdp.exe\u{200B}", tar::EntryType::Regular, b"3", 0o644),
    ]);
    let (mut src, format, entries) = opened(&t);
    let dest = tempfile::tempdir().unwrap();
    // Already there: the picker refuses the name and the next is asked.
    fs::write(dest.path().join("one"), b"theirs").unwrap();
    let mut m = Steps { inner: Held::new(fs::File::open(dest.path()).unwrap().into()), said: Vec::new() };
    let job = Job { archive_name: "p.tar", archive_len: t.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::Folder };
    let o = extract_into(&mut m, &job, &mut src, &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!(o.files, 3);
    // A name that would read otherwise is written with `_` (review AF-L1),
    // which the picker's own check would refuse.
    assert_eq!(m.said, ["part ", "place /one", "place /one 2", "folder /d", "part d exec", "place d/two", "part ", "place /inv_fdp.exe_"]);
    assert!(limen::picker::fill_name("inv_fdp.exe_") && !limen::picker::fill_name("inv\u{202E}fdp.exe"));
    assert_eq!(fs::read(dest.path().join("one")).unwrap(), b"theirs");
    assert_eq!(fs::read(dest.path().join("one 2")).unwrap(), b"1");
    assert_eq!(fs::metadata(dest.path().join("d/two")).unwrap().permissions().mode() & 0o7000, 0, "never setuid");
    assert_eq!(tree(dest.path()), ["d", "d/two", "inv_fdp.exe_", "one", "one 2"], "nothing outside, no link, no part left");

    // A file that isn't what the archive says: its part is discarded.
    struct Lying(Local);
    impl Source for Lying {
        fn read(&mut self, index: u32, at: u64) -> Result<(Vec<u8>, bool), String> {
            self.0.read(index, at).map(|(mut d, end)| {
                d.iter_mut().for_each(|b| *b ^= 1);
                (d, end)
            })
        }
    }
    let z = {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        w.start_file("a.txt", zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(b"hello").unwrap();
        w.finish().unwrap().into_inner()
    };
    let (src, format, entries) = opened(&z);
    let dest = tempfile::tempdir().unwrap();
    let mut m = Steps { inner: Held::new(fs::File::open(dest.path()).unwrap().into()), said: Vec::new() };
    let job = Job { archive_name: "z.zip", archive_len: z.len() as u64, format, entries: &entries, pick: None, at_most: None, keep_free: 0, into: Target::Folder };
    let o = extract_into(&mut m, &job, &mut Lying(src), &AtomicBool::new(false), &mut |_, _| {}).unwrap();
    assert_eq!((o.files, o.unfinished.len()), (0, 1));
    assert_eq!(m.said, ["part ", "discard "]);
    assert_eq!(tree(dest.path()), Vec::<String>::new());
}
