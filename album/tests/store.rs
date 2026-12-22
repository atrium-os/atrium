use album::card::{Card, Labeled};
use album::store::{Error, Store, KEEP_DELETED};
use album::wire::{self, Reply, Request};

fn person(given: &str, family: &str, email: &str) -> Card {
    Card {
        given: given.into(),
        family: family.into(),
        emails: if email.is_empty() { vec![] } else { vec![Labeled { label: "home".into(), value: email.into() }] },
        ..Card::default()
    }
}

fn store() -> (tempfile::TempDir, Store) {
    let d = tempfile::tempdir().unwrap();
    let s = Store::open(d.path()).unwrap();
    (d, s)
}

#[test]
fn a_card_is_kept_and_a_stale_edit_is_refused() {
    let (_d, mut s) = store();
    let c = s.put(person("Ada", "Lovelace", "ada@example.org")).unwrap();
    assert_ne!(c.id, 0);
    assert_eq!(c.rev, 1);
    assert_eq!(s.get(c.id).unwrap(), c);
    let mut a = c.clone();
    a.org = "Analytical".into();
    let a = s.put(a).unwrap();
    assert_eq!(a.rev, 2);
    let mut b = c.clone();
    b.org = "Someone else's edit".into();
    assert_eq!(s.put(b), Err(Error::Stale));
    assert_eq!(s.get(c.id).unwrap().org, "Analytical");
    let mut ghost = c;
    ghost.id = 7;
    assert_eq!(s.put(ghost), Err(Error::NotFound));
}

#[test]
fn an_out_of_shape_card_is_refused_before_anything_is_written() {
    let (_d, mut s) = store();
    let mut c = person("A", "B", "");
    c.note = "x".repeat(album::card::MAX_NOTE + 1);
    assert!(matches!(s.put(c), Err(Error::Refused(_))));
    assert_eq!(s.count().unwrap(), 0);
}

#[test]
fn the_list_comes_in_family_name_order_a_page_at_a_time() {
    let (_d, mut s) = store();
    for (g, f) in [("Grace", "Hopper"), ("Ada", "Lovelace"), ("Alan", "Turing"), ("Edsger", "Dijkstra"), ("Barbara", "Liskov")] {
        s.put(person(g, f, "")).unwrap();
    }
    let (p1, next) = s.list(None, 2).unwrap();
    let names: Vec<_> = p1.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["Edsger Dijkstra", "Grace Hopper"]);
    let (p2, next) = s.list(next, 2).unwrap();
    assert_eq!(p2.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Barbara Liskov", "Ada Lovelace"]);
    let (p3, next) = s.list(next, 2).unwrap();
    assert_eq!(p3.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["Alan Turing"]);
    assert_eq!(next, None);
}

#[test]
fn a_rename_moves_the_card_in_the_list_and_in_search() {
    let (_d, mut s) = store();
    let c = s.put(person("Ada", "Zed", "")).unwrap();
    s.put(person("Bob", "Moss", "")).unwrap();
    let mut c2 = c.clone();
    c2.family = "Able".into();
    s.put(c2).unwrap();
    let (rows, _) = s.list(None, 10).unwrap();
    assert_eq!(rows[0].name, "Ada Able");
    assert!(s.find("zed", 10).unwrap().is_empty(), "the old name's words are gone");
    assert_eq!(s.find("abl", 10).unwrap().len(), 1);
}

#[test]
fn search_needs_every_word_to_start_a_word_of_the_card() {
    let (_d, mut s) = store();
    s.put(person("Ada", "Lovelace", "ada@analytical.example")).unwrap();
    s.put(person("Ada", "Byron", "")).unwrap();
    s.put(person("Charles", "Babbage", "")).unwrap();
    assert_eq!(s.find("ada", 10).unwrap().len(), 2);
    let r = s.find("ADA love", 10).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].name, "Ada Lovelace");
    assert_eq!(r[0].line, "ada@analytical.example");
    assert_eq!(s.find("analyt", 10).unwrap().len(), 1, "email words are found");
    assert!(s.find("velace", 10).unwrap().is_empty(), "only word starts");
    assert!(s.find("  ", 10).unwrap().is_empty());
}

#[test]
fn the_same_person_is_found_by_email_or_by_the_number_without_its_country_code() {
    let (_d, mut s) = store();
    let mut a = person("Ada", "Lovelace", "Ada@Example.org");
    a.phones.push(Labeled { label: "mobile".into(), value: "+91 98765 43210".into() });
    let a = s.put(a).unwrap();
    s.put(person("Other", "Person", "other@example.org")).unwrap();
    let by_mail = person("A", "L", "ada@example.org");
    assert_eq!(s.same_person(&by_mail).unwrap(), vec![a.id]);
    let mut by_phone = person("A", "L", "");
    by_phone.phones.push(Labeled { label: String::new(), value: "098765-43210".into() });
    assert_eq!(s.same_person(&by_phone).unwrap(), vec![a.id]);
    assert!(s.same_person(&a).unwrap().is_empty(), "a card is not its own duplicate");
}

#[test]
fn groups_are_counted() {
    let (_d, mut s) = store();
    let mut a = person("A", "A", "");
    a.groups = vec!["Family".into()];
    let mut b = person("B", "B", "");
    b.groups = vec!["Family".into(), "Work".into()];
    s.put(a).unwrap();
    s.put(b).unwrap();
    assert_eq!(s.groups().unwrap(), vec![("Family".into(), 2), ("Work".into(), 1)]);
}

#[test]
fn a_deleted_card_waits_in_recently_deleted_then_goes() {
    let (_d, mut s) = store();
    let c = s.put(person("Ada", "Lovelace", "ada@example.org")).unwrap();
    assert_eq!(s.delete(c.id, c.rev + 1, 100), Err(Error::Stale));
    assert_eq!(s.count().unwrap(), 1, "a stale delete changes nothing");
    s.delete(c.id, c.rev, 100).unwrap();
    assert_eq!(s.count().unwrap(), 0);
    assert!(s.find("ada", 10).unwrap().is_empty());
    assert!(s.same_person(&person("", "", "ada@example.org")).unwrap().is_empty());
    assert_eq!(s.deleted().unwrap().len(), 1);
    let back = s.restore(c.id).unwrap();
    assert_eq!(back.given, "Ada");
    assert_eq!(s.find("ada", 10).unwrap().len(), 1);
    assert!(s.deleted().unwrap().is_empty());
    s.delete(back.id, back.rev, 100).unwrap();
    assert_eq!(s.purge(100 + KEEP_DELETED).unwrap(), 0, "kept for the whole 30 days");
    assert_eq!(s.purge(101 + KEEP_DELETED).unwrap(), 1);
    assert_eq!(s.restore(c.id), Err(Error::NotFound));
}

#[test]
fn a_second_writer_is_refused() {
    let (d, _s) = store();
    assert!(matches!(Store::open(d.path()), Err(Error::Disk(_))));
}

#[test]
fn a_store_kept_in_one_personas_directory_shows_nothing_of_another() {
    let personal = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut p = Store::open(personal.path()).unwrap();
    let w = Store::open(work.path()).unwrap();
    let c = p.put(person("Ada", "Lovelace", "ada@example.org")).unwrap();
    assert_eq!(w.count().unwrap(), 0);
    assert!(w.find("ada", 10).unwrap().is_empty());
    assert_eq!(w.get(c.id), Err(Error::NotFound));
}

#[test]
fn the_wire_carries_a_request_and_its_answer() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("contacts.sock");
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let dir = d.path().join("store");
    std::fs::create_dir(&dir).unwrap();
    let t = std::thread::spawn(move || {
        let mut s = Store::open(&dir).unwrap();
        for _ in 0..3 {
            let (mut c, _) = l.accept().unwrap();
            wire::serve(&mut c, &mut s, 1000).unwrap();
        }
    });
    let card = match wire::call(&sock, &Request::Put { card: person("Ada", "Lovelace", "") }).unwrap() {
        Reply::Card(c) => c,
        other => panic!("{other:?}"),
    };
    assert_eq!(wire::call(&sock, &Request::Find { text: "love".into(), n: 5 }).unwrap(),
        Reply::Rows(vec![album::store::Summary { id: card.id, name: "Ada Lovelace".into(), line: String::new() }]));
    assert!(matches!(wire::call(&sock, &Request::Get { id: 1 }).unwrap(), Reply::Failed(Error::NotFound)));
    t.join().unwrap();
}

#[test]
fn an_oversized_frame_is_refused_before_it_is_read() {
    use std::io::Write;
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::open(d.path()).unwrap();
    let (mut a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
    let h = aqueduct::Header::new(aqueduct::classes::CLASS_CONTACTS, 1, aqueduct::flag::RESPONSE_EXPECTED,
        u32::try_from(wire::MAX_REQUEST + 1).unwrap());
    a.write_all(&h.encode()).unwrap();
    let e = wire::serve(&mut b, &mut s, 0).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
}

#[test]
fn an_id_prefix_names_a_live_or_deleted_card() {
    let (_d, mut s) = store();
    let a = s.put(person("Ada", "Lovelace", "")).unwrap();
    let b = s.put(person("Bob", "Moss", "")).unwrap();
    let ha = format!("{:032x}", a.id);
    assert_eq!(s.with_prefix(&ha[..8]).unwrap(), vec![a.id]);
    assert_eq!(s.with_prefix(&ha).unwrap(), vec![a.id]);
    assert_eq!(s.with_prefix(&ha[..8].to_uppercase()).unwrap(), vec![a.id]);
    s.delete(b.id, b.rev, 1).unwrap();
    assert_eq!(s.with_prefix(&format!("{:032x}", b.id)[..6]).unwrap(), vec![b.id]);
    assert!(s.with_prefix("abc").is_err());
    assert!(s.with_prefix("zzzz").is_err());
    assert!(s.with_prefix(&"0".repeat(33)).is_err());
}

#[test]
fn many_new_cards_go_in_together_each_answered() {
    let (_d, mut s) = store();
    let mut bad = person("", "", "");
    bad.note = "nameless".into();
    let mut old = person("Old", "Card", "");
    old.id = 5;
    let r = s.put_new(vec![person("Ada", "Lovelace", "a@x.org"), bad, old, person("Bob", "Moss", ""), person("A", "L", "A@x.org")], false).unwrap();
    assert_eq!(r[4], Err(Error::Alike), "the same email earlier in the batch");
    let r2 = s.put_new(vec![person("A", "L", "a@x.org")], true).unwrap();
    assert!(r2[0].is_ok(), "kept both when asked");
    s.delete(r2[0].clone().unwrap(), 1, 0).unwrap();
    assert!(r[0].is_ok() && r[3].is_ok());
    assert!(matches!(r[1], Err(Error::Refused(_))) && matches!(r[2], Err(Error::Refused(_))));
    assert_eq!(s.count().unwrap(), 2);
    assert_eq!(s.find("ada", 5).unwrap().len(), 1, "indexed as one put would");
    assert_eq!(s.same_person(&person("", "", "a@x.org")).unwrap(), vec![*r[0].as_ref().unwrap()]);
    let too_many: Vec<Card> = (0..501).map(|i| person(&format!("P{i}"), "", "")).collect();
    assert!(matches!(wire::answer(&mut s, Request::PutMany { cards: too_many, keep_both: true }, 0), Reply::Failed(Error::Refused(_))));
}

#[test]
fn many_cards_come_back_in_replies_that_fit() {
    let (_d, mut s) = store();
    let mut ids = Vec::new();
    for i in 0..40 {
        let mut c = person(&format!("P{i}"), "", "");
        c.note = "\"".repeat(album::card::MAX_NOTE);
        ids.push(s.put(c).unwrap().id);
    }
    s.delete(ids[3], 1, 0).unwrap();
    let mut calls = 0;
    let got = wire::fetch(&ids, &mut |r: &Request| {
        calls += 1;
        let reply = wire::answer(&mut s, r.clone(), 0);
        assert!(serde_json::to_vec(&reply).unwrap().len() <= wire::MAX_REPLY, "a reply fits the frame");
        Ok(reply)
    }).unwrap();
    assert_eq!(got.len(), 39, "the deleted one left out");
    assert_eq!(got[3].given, "P4", "in order");
    assert!(calls > 1, "40 notes of 32 KiB JSON don't fit one reply");
    let too_many = vec![1u128; wire::MAX_GET_MANY + 1];
    assert!(matches!(wire::answer(&mut s, Request::GetMany { ids: too_many }, 0), Reply::Failed(_)));
}

#[test]
fn the_read_only_socket_answers_reads_and_changes_nothing() {
    let d = tempfile::tempdir().unwrap();
    let sock = d.path().join("contacts-read.sock");
    let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let dir = d.path().join("store");
    std::fs::create_dir(&dir).unwrap();
    let ada = {
        let mut s = Store::open(&dir).unwrap();
        s.put(person("Ada", "Lovelace", "ada@example.org")).unwrap()
    };
    let asks = [
        Request::Put { card: person("Eve", "Mallory", "") },
        Request::PutMany { cards: vec![person("Eve", "Mallory", "")], keep_both: true },
        Request::Delete { id: ada.id, rev: ada.rev },
        Request::Deleted,
        Request::Restore { id: ada.id },
        Request::Find { text: "love".into(), n: 5 },
        Request::GetMany { ids: vec![ada.id] },
    ];
    let n = asks.len();
    let probe = dir.clone();
    let t = std::thread::spawn(move || {
        let mut s = Store::open(&probe).unwrap();
        for _ in 0..n {
            let (mut c, _) = l.accept().unwrap();
            wire::serve_read(&mut c, &mut s).unwrap();
        }
    });
    for ask in &asks[..5] {
        assert!(!ask.reads_only());
        assert!(matches!(wire::call(&sock, ask).unwrap(), Reply::Failed(Error::Refused(_))), "{ask:?}");
    }
    assert!(matches!(wire::call(&sock, &asks[5]).unwrap(), Reply::Rows(r) if r.len() == 1));
    assert!(matches!(wire::call(&sock, &asks[6]).unwrap(), Reply::Cards { cards, .. } if cards.len() == 1));
    t.join().unwrap();
    let s = Store::open(&dir).unwrap();
    assert_eq!(s.count().unwrap(), 1, "nothing was written");
    assert_eq!(s.get(ada.id).unwrap().rev, ada.rev);
}
