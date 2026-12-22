use album::store::Store;
use album::wire::{answer, Request, Reply};
use atrium_contacts::cli::{run, Decoded, Done, Env};

struct Book {
    _d: tempfile::TempDir,
    s: Store,
}

impl Env for Book {
    fn album(&mut self, r: &Request) -> Result<Reply, String> {
        Ok(answer(&mut self.s, r.clone(), 1000))
    }
    fn decode(&mut self, file: std::fs::File) -> Result<Decoded, String> {
        let mut d = atrium_contacts_decode::decode::Decoder::default();
        atrium_contacts::decode_with(|| Ok(move |a: &atrium_contacts_decode::Ask, f| d.call(a.clone(), f)), file)
    }
}

impl Book {
    fn new() -> Book {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(d.path()).unwrap();
        Book { _d: d, s }
    }
    fn run(&mut self, args: &[&str], tty: bool) -> (Done, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let done = run(&args, self, &mut out, tty);
        (done, String::from_utf8(out).unwrap())
    }
    fn ok(&mut self, args: &[&str]) -> String {
        let (d, out) = self.run(args, false);
        assert_eq!(d.status, 0, "{args:?}: {}", d.said);
        out
    }
}

#[test]
fn add_list_find_show_edit_delete_restore() {
    let mut b = Book::new();
    let id = b.ok(&["add", "--given", "Ada", "--family", "Lovelace", "--email", "work=ada@example.org", "--phone", "+44 20 7946 0000", "--group", "Friends"]);
    let id = id.trim().to_string();
    assert_eq!(id.len(), 8);
    b.ok(&["add", "--org", "Analytical Engines Ltd"]);
    assert_eq!(b.ok(&["count"]), "2\n");
    assert_eq!(b.ok(&["list"]), format!("{}\tAnalytical Engines Ltd\n{id}\tAda Lovelace\tada@example.org\n",
        b.ok(&["find", "analytical", "engines"]).split('\t').next().unwrap()));
    let shown = b.ok(&["show", &id[..5]]);
    assert!(shown.contains("email\tada@example.org (work)\n"), "{shown}");
    assert!(shown.contains("group\tFriends\n"));
    b.ok(&["edit", &id, "--email", "a@one.example", "--email", "b@two.example", "--birthday", "12-10"]);
    let shown = b.ok(&["show", &id]);
    assert!(!shown.contains("ada@example.org"), "a named list starts again: {shown}");
    assert!(shown.contains("a@one.example") && shown.contains("b@two.example") && shown.contains("birthday\t12-10"));
    assert_eq!(b.ok(&["groups"]), "Friends\t1\n");
    b.ok(&["delete", &id]);
    assert_eq!(b.ok(&["count"]), "1\n");
    assert!(b.ok(&["deleted"]).starts_with(&format!("{id}\tAda Lovelace")));
    b.ok(&["restore", &id]);
    assert_eq!(b.ok(&["find", "ada"]).lines().count(), 1);
}

#[test]
fn mistakes_are_said_and_change_nothing() {
    let mut b = Book::new();
    let (d, _) = b.run(&["add", "--given"], false);
    assert_eq!(d.status, 2);
    let (d, _) = b.run(&["add", "--colour", "red"], false);
    assert_eq!(d.status, 2);
    let (d, _) = b.run(&["add", "--birthday", "1815-13-10", "--given", "A"], false);
    assert_eq!(d.status, 1, "Album refuses month 13: {}", d.said);
    let (d, _) = b.run(&["add", "--note", "nobody"], false);
    assert_eq!(d.status, 1, "a card needs a name: {}", d.said);
    let (d, _) = b.run(&["show", "abcd"], false);
    assert_eq!((d.status, d.said.contains("no such card")), (1, true));
    let (d, _) = b.run(&["show", "xyz!"], false);
    assert_eq!(d.status, 1);
    assert_eq!(b.ok(&["count"]), "0\n");
}

#[test]
fn what_others_wrote_reaches_a_terminal_shown_not_obeyed() {
    let mut b = Book::new();
    // Bidi controls may be kept in a name; a terminal sees them spelled out.
    b.ok(&["add", "--given", "evil\u{202E}gnp.exe"]);
    let (d, out) = b.run(&["list"], true);
    assert_eq!(d.status, 0);
    assert!(out.contains("evil\\u{202e}gnp.exe") && !out.contains('\u{202E}'), "{out}");
    // Escapes never get in at all.
    let (d, _) = b.run(&["add", "--given", "a\u{1b}[2J"], false);
    assert_eq!(d.status, 1);
}

#[test]
fn import_reads_through_the_decoder_and_leaves_out_likely_duplicates() {
    let mut b = Book::new();
    b.ok(&["add", "--given", "Ada", "--family", "Lovelace", "--email", "ada@example.org"]);
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("in.vcf");
    std::fs::write(&f, "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:A. Lovelace\r\nEMAIL:ADA@example.org\r\nEND:VCARD\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nN:Babbage;Charles;;;\r\nTEL;TYPE=WORK:+44 1\r\nPHOTO:abc\r\nEND:VCARD\r\n").unwrap();
    let out = b.ok(&["import", f.to_str().unwrap()]);
    assert!(out.starts_with("1 added\n1 look like ones you have"), "{out}");
    assert!(out.contains("left out: photos"), "{out}");
    assert_eq!(b.ok(&["count"]), "2\n");
    let out = b.ok(&["import", "--keep-both", f.to_str().unwrap()]);
    assert!(out.starts_with("2 added\n"), "{out}");
    // Export writes what import reads.
    let v = b.ok(&["export"]);
    assert_eq!(v.matches("BEGIN:VCARD").count(), 4);
    std::fs::write(&f, &v).unwrap();
    let mut c = Book::new();
    assert!(c.ok(&["import", "--keep-both", f.to_str().unwrap()]).starts_with("4 added"));
    assert_eq!(c.ok(&["find", "babbage"]).lines().count(), 2);
    // Only regular files, never through a link.
    let link = dir.path().join("link.vcf");
    std::os::unix::fs::symlink(&f, &link).unwrap();
    let (d, _) = b.run(&["import", link.to_str().unwrap()], false);
    assert_eq!(d.status, 1);
    let (d, _) = b.run(&["import", dir.path().to_str().unwrap()], false);
    assert_eq!(d.status, 1);
}

#[test]
fn export_can_take_one_group() {
    let mut b = Book::new();
    b.ok(&["add", "--given", "A", "--group", "Family"]);
    b.ok(&["add", "--given", "B", "--group", "Work"]);
    let v = b.ok(&["export", "--group", "Family"]);
    assert!(v.contains("FN:A\r\n") && !v.contains("FN:B\r\n"), "{v}");
}

#[test]
fn import_batches_fit_album_s_request_bound() {
    let big = |i: usize| album::card::Card { given: format!("P{i}"), note: "n".repeat(10_000), ..album::card::Card::default() };
    let b = atrium_contacts::batches((0..100).map(big).collect());
    assert!(b.len() > 1);
    for x in &b {
        let req = album::wire::Request::PutMany { cards: x.clone(), keep_both: false };
        assert!(serde_json::to_vec(&req).unwrap().len() <= album::wire::MAX_REQUEST);
    }
    let small = atrium_contacts::batches((0..1200).map(|i| album::card::Card { given: format!("P{i}"), ..album::card::Card::default() }).collect());
    assert_eq!(small.iter().map(Vec::len).collect::<Vec<_>>(), [500, 500, 200]);
}
