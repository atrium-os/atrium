//! The `notes` command (notes.md §6 (a)).

use atrium_notes::cli::{run, visible, Done};
use atrium_notes::store::{Store, MAX_NOTE};

const T: u64 = 1_766_400_000;

fn go(s: &mut Store, args: &[&str], input: &[u8], tty: bool) -> (Done, String) {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut out = Vec::new();
    let d = run(&args, s, T, &mut &input[..], &mut out, tty);
    (d, String::from_utf8(out).unwrap())
}

#[test]
fn new_list_show_delete_restore() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), T).unwrap();
    let (d, id) = go(&mut s, &["new", "Buy", "rice"], b"", false);
    assert_eq!(d.status, 0);
    let id = id.trim().to_string();
    assert_eq!(id.len(), 12);
    let (_, list) = go(&mut s, &["list"], b"", false);
    assert!(list.contains("Buy rice") && list.starts_with(&id), "{list}");
    assert_eq!(go(&mut s, &["show", &id[..6]], b"", false).1, "Buy rice");
    assert_eq!(go(&mut s, &["delete", &id], b"", false).0.status, 0);
    assert!(go(&mut s, &["list"], b"", false).1.is_empty());
    assert!(go(&mut s, &["list", "--deleted"], b"", false).1.contains("Buy rice"));
    assert_eq!(go(&mut s, &["delete", &id], b"", false).0.status, 1, "already deleted");
    assert_eq!(go(&mut s, &["restore", &id], b"", false).0.status, 0);
    assert!(go(&mut s, &["list"], b"", false).1.contains("Buy rice"));
}

#[test]
fn stdin_and_import_are_bounded_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path().join("n").as_path(), T).unwrap();
    assert_eq!(go(&mut s, &["new", "-"], b"from\nstdin", false).0.status, 0);
    let big = vec![b'a'; MAX_NOTE + 1];
    let (d, _) = go(&mut s, &["new", "-"], &big, false);
    assert_eq!(d.status, 1);
    assert!(d.said.contains("1 MiB"), "{}", d.said);
    let (d, _) = go(&mut s, &["new", "-"], b"a\0b", false);
    assert!(d.said.contains("isn't text"));
    let good = dir.path().join("good.md");
    let bad = dir.path().join("bad.bin");
    std::fs::write(&good, "Imported\nbody").unwrap();
    std::fs::write(&bad, [0xff, 0xfe]).unwrap();
    let (d, out) = go(&mut s, &["import", good.to_str().unwrap(), bad.to_str().unwrap()], b"", false);
    assert_eq!(d.status, 1, "one failed");
    assert!(out.contains("good.md") && d.said.contains("bad.bin"), "{out} / {}", d.said);
    assert_eq!(s.list(false).len(), 2);
}

#[test]
fn ids_must_be_unique_and_well_formed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), T).unwrap();
    for i in 0..40 {
        s.create(&format!("n{i}"), T).unwrap();
    }
    assert!(go(&mut s, &["show", "abc"], b"", false).0.said.contains("4 to 32"));
    assert!(go(&mut s, &["show", "../x"], b"", false).0.said.contains("not a note id"));
    assert!(go(&mut s, &["show", "ffffffffffff"], b"", false).0.said.contains("no such note"));
    // Forty notes: some 1-hex-digit starts are shared; ask with 4 digits of
    // two notes that share their first 4 only if they do.
    let ids: Vec<String> = s.list(false).iter().map(|m| atrium_notes::store::hex(&m.id)).collect();
    for id in &ids {
        let shared = ids.iter().filter(|o| o.starts_with(&id[..4])).count();
        let d = go(&mut s, &["show", &id[..4]], b"", false).0;
        assert_eq!(d.status != 0, shared > 1, "{id}");
    }
}

#[test]
fn a_note_cannot_drive_the_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(dir.path(), T).unwrap();
    let evil = "title\n\x1b]7770;pass;list\x07\u{202e}gnp.exe\ttab";
    let id = s.create(evil, T).unwrap();
    let h = atrium_notes::store::hex(&id);
    let (_, tty) = go(&mut s, &["show", &h], b"", true);
    assert!(!tty.contains('\x1b') && !tty.contains('\x07') && !tty.contains('\u{202e}'), "{tty:?}");
    assert!(tty.contains("^[]7770") && tty.contains("\\u{202e}") && tty.contains("\ttab"), "{tty:?}");
    let (_, raw) = go(&mut s, &["export", &h], b"", false);
    assert_eq!(raw, evil, "to a file, as is");
    assert_eq!(visible("a\u{7f}b"), "a\\u{7f}b");
}

#[test]
fn a_second_store_refuses_changes_but_reads() {
    let dir = tempfile::tempdir().unwrap();
    let mut owner = Store::open(dir.path(), T).unwrap();
    owner.create("held", T).unwrap();
    let mut s = Store::open(dir.path(), T).unwrap();
    assert!(go(&mut s, &["list"], b"", false).1.contains("held"));
    let d = go(&mut s, &["new", "x"], b"", false).0;
    assert_eq!(d.status, 1);
    assert_eq!(owner.list(false).len(), 1);
}
