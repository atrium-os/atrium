//! The notes on disk (notes.md §3): atomic saves, the index and its
//! rebuild, Recently deleted, the bounds, and one writer at a time.

use std::fs;

use atrium_notes::store::{self, hex, Refused, Store, KEEP_DELETED, MAX_NOTE};

const T: u64 = 1_766_400_000;

#[test]
fn notes_are_kept_across_opens() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = {
        let mut s = Store::open(d.path(), T).unwrap();
        let a = s.create("", T).unwrap();
        s.write(&a, "# Shopping\n- [ ] milk\n", T + 5).unwrap();
        let b = s.create("Call Priya", T + 10).unwrap();
        s.pin(&a, true).unwrap();
        (a, b)
    };
    let s = Store::open(d.path(), T + 20).unwrap();
    assert!(!s.rebuilt);
    let l = s.list(false);
    assert_eq!(l.iter().map(|m| (m.id, m.title.as_str(), m.pinned)).collect::<Vec<_>>(), vec![(a, "Shopping", true), (b, "Call Priya", false)]);
    assert_eq!(s.read(&a).unwrap(), "# Shopping\n- [ ] milk\n");
    assert_eq!(l[0].changed, T + 5);
    assert_eq!(fs::read_to_string(d.path().join(format!("{}.md", hex(&a)))).unwrap(), "# Shopping\n- [ ] milk\n", "plain Markdown on disk");
}

#[test]
fn a_torn_temporary_and_a_bad_index_lose_nothing_but_pins() {
    let d = tempfile::tempdir().unwrap();
    let a = {
        let mut s = Store::open(d.path(), T).unwrap();
        let a = s.create("first", T).unwrap();
        s.pin(&a, true).unwrap();
        a
    };
    // A crash mid-save: a half-written temporary, the note itself intact.
    fs::write(d.path().join(".tmp-0123"), b"fir").unwrap();
    fs::write(d.path().join("index"), b"ANX1\xff\xff\xff\xff junk").unwrap();
    let s = Store::open(d.path(), T + 1).unwrap();
    assert!(s.rebuilt, "the index was refused whole");
    assert_eq!(s.read(&a).unwrap(), "first");
    assert!(!s.list(false)[0].pinned, "pins are what a rebuild loses");
    assert!(!d.path().join(".tmp-0123").exists(), "the stale temporary is cleaned up");
}

#[test]
fn files_it_would_not_write_are_listed_not_dropped() {
    let d = tempfile::tempdir().unwrap();
    drop(Store::open(d.path(), T).unwrap());
    let bin = [0x11u8; 16];
    let big = [0x22u8; 16];
    fs::write(d.path().join(format!("{}.md", hex(&bin))), b"a\0b").unwrap();
    fs::write(d.path().join(format!("{}.md", hex(&big))), vec![b'x'; MAX_NOTE + 1]).unwrap();
    fs::write(d.path().join("NOTES.MD"), b"not one of ours").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", d.path().join(format!("{}.md", "33".repeat(16)))).unwrap();
    let s = Store::open(d.path(), T).unwrap();
    let mut why: Vec<_> = s.list(false).iter().map(|m| (m.id, m.unreadable)).collect();
    why.sort();
    assert_eq!(why, vec![(bin, Some("it isn't text")), (big, Some("it is over 1 MiB"))], "no link followed, no odd name read");
    assert_eq!(s.read(&bin), Err(Refused::NotText("it isn't text")));
    assert_eq!(s.bytes(&bin).unwrap(), b"a\0b", "Export gives the bytes as they are");
}

#[test]
fn recently_deleted_keeps_30_days_and_survives_a_rebuild() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path(), T).unwrap();
    let a = s.create("gone soon", T).unwrap();
    let b = s.create("back again", T).unwrap();
    s.pin(&b, true).unwrap();
    // A note last changed long ago: its file's time is old.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    fs::File::options().write(true).open(d.path().join(format!("{}.md", hex(&a)))).unwrap().set_modified(old).unwrap();
    s.delete(&a, T + 100).unwrap();
    s.delete(&b, T + 100).unwrap();
    assert_eq!(s.list(true).len(), 2);
    assert!(s.list(false).is_empty());
    s.restore(&b).unwrap();
    assert_eq!(s.read(&b).unwrap(), "back again");
    assert!(!s.get(&b).unwrap().pinned, "a deleted note comes back unpinned");
    drop(s);
    // The time it was deleted is on the file too: a rebuilt index keeps it.
    fs::remove_file(d.path().join("index")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let s = Store::open(d.path(), now).unwrap();
    let at = s.get(&a).unwrap().deleted.unwrap();
    assert!(now.abs_diff(at) < 60, "deleted at the move, not the note's old change time ({at} vs {now})");
    drop(s);
    let mut s = Store::open(d.path(), now + KEEP_DELETED - 1).unwrap();
    assert_eq!(s.list(true).len(), 1);
    assert_eq!(s.purge(now + KEEP_DELETED + 1).unwrap(), 1);
    assert!(s.list(true).is_empty() && !d.path().join("deleted").join(format!("{}.md", hex(&a))).exists());
    assert_eq!(s.read(&b).unwrap(), "back again");
}

#[test]
fn bounds_refuse_and_write_nothing() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path(), T).unwrap();
    let a = s.create("short", T).unwrap();
    let long = "x".repeat(MAX_NOTE + 1);
    assert_eq!(s.write(&a, &long, T + 1), Err(Refused::TooLong));
    assert_eq!(s.create(&long, T + 1), Err(Refused::TooLong));
    assert_eq!(s.read(&a).unwrap(), "short");
    assert_eq!(s.get(&a).unwrap().changed, T);
    assert_eq!(s.write(&[9; 16], "x", T), Err(Refused::NoSuchNote));
    // 64 MiB in all: 64 notes of 1 MiB, then nothing more.
    let mib = "y".repeat(MAX_NOTE);
    let mut made = 0;
    loop {
        match s.create(&mib, T) {
            Ok(_) => made += 1,
            Err(e) => {
                assert_eq!(e, Refused::Full);
                break;
            }
        }
        assert!(made <= 64);
    }
    assert_eq!(made, 63, "with the short note there is room for 63 more");
    assert!(s.total() <= store::MAX_ALL);
}

#[test]
fn a_second_opener_only_reads() {
    let d = tempfile::tempdir().unwrap();
    let mut first = Store::open(d.path(), T).unwrap();
    let a = first.create("mine", T).unwrap();
    let mut second = Store::open(d.path(), T).unwrap();
    assert!(second.read_only() && !first.read_only());
    assert_eq!(second.read(&a).unwrap(), "mine");
    assert_eq!(second.write(&a, "theirs", T), Err(Refused::ReadOnly));
    assert_eq!(second.create("x", T), Err(Refused::ReadOnly));
    assert_eq!(second.delete(&a, T), Err(Refused::ReadOnly));
    drop(first);
    let mut third = Store::open(d.path(), T).unwrap();
    assert!(!third.read_only(), "the lock goes with the store");
    third.write(&a, "now mine", T + 1).unwrap();
}

#[test]
fn titles() {
    assert_eq!(store::title("\n\n  # Trip to Goa\nbody"), "Trip to Goa");
    assert_eq!(store::title("- [ ] buy milk"), "buy milk");
    assert_eq!(store::title("> \u{202E}evil"), "evil");
    assert_eq!(store::title("   \n#\n"), "");
    assert_eq!(store::title(&"é".repeat(200)).chars().count(), store::TITLE_CHARS);
}

#[test]
fn a_lost_index_still_finds_it_deleted_now() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path(), T).unwrap();
    let a = s.create("old note", T).unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let file = d.path().join(format!("{}.md", hex(&a)));
    fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
    // The time goes on the file before the move: as if the process died
    // right after the rename, with the index lost.
    s.delete(&a, T).unwrap();
    drop(s);
    fs::remove_file(d.path().join("index")).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let s = Store::open(d.path(), now).unwrap();
    assert_eq!(s.list(true).len(), 1, "kept in Recently deleted, not erased as 30 days old");
}

#[test]
fn a_fifo_in_place_of_a_note_does_not_hang_the_start() {
    let d = tempfile::tempdir().unwrap();
    drop(Store::open(d.path(), T).unwrap());
    let p = d.path().join(format!("{}.md", "44".repeat(16)));
    let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
    // SAFETY: a valid path string.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let s = Store::open(d.path(), T).unwrap();
    assert!(s.list(false).is_empty(), "not a regular file: not a note");
}
