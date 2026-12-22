use album::store::Store;
use album::wire::{answer, Request, Reply};
use atrium_contacts::cli::{run, Done};

struct Book {
    _d: tempfile::TempDir,
    s: Store,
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
        let s = &mut self.s;
        let mut ask = |r: &Request| -> Result<Reply, String> { Ok(answer(s, r.clone(), 1000)) };
        let done = run(&args, &mut ask, &mut out, tty);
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
