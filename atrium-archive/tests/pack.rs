//! Making archives (archive.md §4 New archive), read back through the
//! real decoder.

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};

use atrium_archive::pack::{pack, Input, PackFormat};
use atrium_archive::{Answer, Ask, Entry, Kind};
use atrium_archive_decode::decode::Decoder;

fn read_back(f: &File) -> (Decoder, Vec<Entry>) {
    let mut d = Decoder::default();
    let Ok(Answer::Opened { .. }) = d.call(Ask::Open, Some(f.try_clone().unwrap())) else { panic!("open") };
    let Ok(Answer::Page { entries, next: None, stopped: None }) = d.call(Ask::List { from: 0 }, None) else { panic!("list") };
    (d, entries)
}

fn bytes(d: &mut Decoder, i: u32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Ok(Answer::Bytes { data, end }) = d.call(Ask::Read { index: i, at: out.len() as u64 }, None) else { panic!("read") };
        out.extend(data);
        if end {
            return out;
        }
    }
}

fn inputs(root: &std::path::Path) -> Vec<Input> {
    let pick = root.join("pick");
    fs::create_dir_all(pick.join("sub/deeper")).unwrap();
    fs::write(pick.join("a.txt"), b"alpha").unwrap();
    fs::write(pick.join("sub/deeper/b.bin"), vec![7u8; 300_000]).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", pick.join("link")).unwrap();
    let fifo = std::ffi::CString::new(pick.join("fifo").to_str().unwrap()).unwrap();
    // SAFETY: mkfifo reads a NUL-terminated path we own.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    fs::write(root.join("lone.txt"), b"lone").unwrap();
    let dir: OwnedFd = File::open(&pick).unwrap().into();
    vec![
        Input::File { name: "lone.txt".into(), file: File::open(root.join("lone.txt")).unwrap() },
        Input::Folder { name: "pick".into(), dir },
        Input::File { name: "lone.txt".into(), file: File::open(root.join("lone.txt")).unwrap() },
    ]
}

#[test]
fn both_formats_round_trip_and_leave_links_and_fifos_out() {
    for format in [PackFormat::Zip, PackFormat::TarGz] {
        let root = tempfile::tempdir().unwrap();
        let out = tempfile::tempfile().unwrap();
        let p = pack(inputs(root.path()), format, out.try_clone().unwrap(), &AtomicBool::new(false), &mut |_, _| {}).unwrap();
        assert_eq!((p.files, p.folders), (4, 3), "{format:?}");
        let mut skipped: Vec<&str> = p.skipped.iter().map(|(n, _)| n.as_str()).collect();
        skipped.sort();
        assert_eq!(skipped, ["pick/fifo", "pick/link"], "never followed, never opened");
        let (mut d, entries) = read_back(&out);
        let names: Vec<(&str, Kind)> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert!(names.contains(&("lone.txt", Kind::File)) && names.contains(&("lone.txt 2", Kind::File)), "{names:?}");
        let i = entries.iter().position(|e| e.name == "pick/sub/deeper/b.bin").unwrap();
        assert_eq!(bytes(&mut d, u32::try_from(i).unwrap()), vec![7u8; 300_000], "{format:?}");
        let a = entries.iter().position(|e| e.name == "pick/a.txt").unwrap();
        assert_eq!(bytes(&mut d, u32::try_from(a).unwrap()), b"alpha");
    }
}

#[test]
fn a_cancelled_or_failed_pack_leaves_an_empty_file() {
    let root = tempfile::tempdir().unwrap();
    let mut out = tempfile::tempfile().unwrap();
    out.write_all(b"old").unwrap();
    let cancel = AtomicBool::new(false);
    let r = pack(inputs(root.path()), PackFormat::TarGz, out.try_clone().unwrap(), &cancel, &mut |_, files| {
        if files >= 1 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert_eq!(r, Err("Cancelled".into()));
    assert_eq!(out.metadata().unwrap().len(), 0, "no half archive that looks whole");
}

#[test]
fn the_item_bound_is_over_the_whole_walk_not_each_folder() {
    use atrium_archive::pack::pack_bounded;
    let root = tempfile::tempdir().unwrap();
    for d in ["one", "two"] {
        fs::create_dir(root.path().join(d)).unwrap();
        for i in 0..4 {
            fs::write(root.path().join(d).join(format!("f{i}")), b"x").unwrap();
        }
    }
    let both = || -> Vec<Input> {
        ["one", "two"].iter().map(|d| Input::Folder { name: (*d).into(), dir: File::open(root.path().join(d)).unwrap().into() }).collect()
    };
    // 2 folders + 8 files = 10 items; each folder alone (5) is under 8.
    let out = tempfile::tempfile().unwrap();
    let r = pack_bounded(both(), PackFormat::Zip, out.try_clone().unwrap(), &AtomicBool::new(false), &mut |_, _| {}, 8);
    assert_eq!(r, Err("more than 8 items were picked".into()));
    assert_eq!(out.metadata().unwrap().len(), 0);
    let p = pack_bounded(both(), PackFormat::Zip, tempfile::tempfile().unwrap(), &AtomicBool::new(false), &mut |_, _| {}, 10).unwrap();
    assert_eq!((p.files, p.folders), (8, 2));
}
