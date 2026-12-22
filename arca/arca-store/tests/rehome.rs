//! Moving an item to another recipient (Passwords' recipient change and
//! Recently deleted): the value goes with it, the old recipient loses it,
//! and the store reopens with one copy.

use arca_store::*;

fn root() -> RootKey {
    RootKey::from_bytes(&[1; 32]).unwrap()
}

fn site(h: &str) -> Recipient {
    Recipient::endpoint(Scheme::Https, h, 443, None).unwrap()
}

#[test]
fn an_item_moves_with_its_value_and_leaves_nothing_behind() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root()).unwrap();
    let (a, b) = (site("mail.example"), site("new.example"));
    let m = s.add(NewItem { persona: "main", recipient: a.clone(), class: Class::WhileUnlocked, kind: Kind::Password, provenance: Provenance::UserTyped, account: "ana", scope: b"", value: b"hunter2" }).unwrap();
    let moved = s.rehome(&m.id, &Access { persona: "main", recipient: &a }, &b, b"kept").unwrap();
    assert_eq!(moved.id, m.id, "the id goes with it");
    assert_eq!((moved.account.as_str(), moved.created, moved.scope.as_slice(), moved.kind), ("ana", m.created, &b"kept"[..], Kind::Password));
    assert!(s.release(&m.id, &Access { persona: "main", recipient: &a }, None).is_err(), "the old recipient has nothing");
    assert!(s.rehome(&m.id, &Access { persona: "main", recipient: &b }, &b, b"").is_err(), "not onto itself");
    assert_eq!(s.release(&moved.id, &Access { persona: "main", recipient: &b }, None).unwrap().1.as_ref(), b"hunter2");
    assert!(s.rehome(&moved.id, &Access { persona: "work", recipient: &b }, &a, b"").is_err(), "another persona can't name it");

    let all = s.list_persona("main", &|_| true).unwrap();
    assert_eq!(all.iter().map(|m| m.id).collect::<Vec<_>>(), vec![moved.id]);
    assert!(s.list_persona("main", &|r| *r == a).unwrap().is_empty());

    drop(s);
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root()).unwrap();
    assert_eq!(s.list_persona("main", &|_| true).unwrap().len(), 1, "one copy after reopening");
    s.lock();
    assert!(s.rehome(&moved.id, &Access { persona: "main", recipient: &b }, &a, b"").is_err(), "locked");
}

/// A crash after the new sealing was written but before the old group was:
/// both files hold the id, and opening keeps the moved one only.
#[test]
fn a_move_cut_short_leaves_the_item_in_one_place() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root()).unwrap();
    let (a, b) = (site("mail.example"), site("new.example"));
    let add = |s: &mut Store, acct: &str| s.add(NewItem { persona: "main", recipient: a.clone(), class: Class::WhileUnlocked, kind: Kind::Password, provenance: Provenance::UserTyped, account: acct, scope: b"", value: b"v" }).unwrap();
    let m = add(&mut s, "ana");
    let other = add(&mut s, "bo");
    let groups = d.path().join("groups");
    let before: Vec<(std::path::PathBuf, Vec<u8>)> = std::fs::read_dir(&groups).unwrap().map(|e| {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        (p, b)
    }).collect();
    assert_eq!(before.len(), 1);
    s.rehome(&m.id, &Access { persona: "main", recipient: &a }, &b, b"").unwrap();
    drop(s);
    // Put the old group back as it was before the move.
    std::fs::write(&before[0].0, &before[0].1).unwrap();
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root()).unwrap();
    let all = s.list_persona("main", &|_| true).unwrap();
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(all.iter().find(|x| x.id == m.id).map(|x| x.recipient.clone()), Some(b.clone()), "the moved copy won");
    assert!(all.iter().any(|x| x.id == other.id), "the other item stayed");
    drop(s);
    let mut s = Store::open(d.path(), "alice").unwrap();
    s.unlock(&root()).unwrap();
    assert_eq!(s.list_persona("main", &|_| true).unwrap().len(), 2, "and the stale copy is gone from disk");
}

/// The version that decides between two copies is read in the clear: a
/// planted higher version that doesn't open stops loading, and the good
/// copy stays on disk untouched.
#[test]
fn a_forged_higher_copy_destroys_nothing() {
    let d = tempfile::tempdir().unwrap();
    let mut s = Store::create(d.path(), "alice", &root()).unwrap();
    let (a, b) = (site("mail.example"), site("new.example"));
    let m = s.add(NewItem { persona: "main", recipient: a.clone(), class: Class::WhileUnlocked, kind: Kind::Password, provenance: Provenance::UserTyped, account: "ana", scope: b"", value: b"v" }).unwrap();
    s.add(NewItem { persona: "main", recipient: a.clone(), class: Class::WhileUnlocked, kind: Kind::Password, provenance: Provenance::UserTyped, account: "bo", scope: b"", value: b"w" }).unwrap();
    let groups = d.path().join("groups");
    let files = |g: &std::path::Path| -> Vec<std::path::PathBuf> { std::fs::read_dir(g).unwrap().map(|e| e.unwrap().path()).collect() };
    let old = files(&groups)[0].clone();
    let old_bytes = std::fs::read(&old).unwrap();
    s.rehome(&m.id, &Access { persona: "main", recipient: &a }, &b, b"").unwrap();
    drop(s);
    std::fs::write(&old, &old_bytes).unwrap();
    // Raise the moved copy's version in the clear: its seal no longer opens.
    let new = files(&groups).into_iter().find(|p| *p != old).unwrap();
    let mut nb = std::fs::read(&new).unwrap();
    let at = nb.windows(16).position(|w| w == m.id.0).unwrap() + 16;
    nb[at..at + 8].copy_from_slice(&[0x7f; 8]);
    std::fs::write(&new, &nb).unwrap();
    let mut s = Store::open(d.path(), "alice").unwrap();
    assert!(matches!(s.unlock(&root()), Err(Error::Corrupt(_))), "refused, not resolved");
    assert_eq!(std::fs::read(&old).unwrap(), old_bytes, "the good copy is untouched");
}
