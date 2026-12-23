//! Passwords' ops (passwords.md §3): only the system-granted Passwords app
//! gets them, for its own person; Show, a site change, Delete and Put Back
//! each wait for Sigillum's sheet, whose words arcad writes; a deleted
//! sign-in stops reaching its site at once and is gone after 30 days.

use arca_store::codec::{Reader, Writer};
use arca_store::{Recipient, Scheme};
use arcad::courier::CourierLabel;
use arcad::label::{Label, PasswordsApp, Resolver};
use arcad::proto::{courier_op as cop, op, pw_op, status};
use arcad::server::State;

fn body(f: impl FnOnce(&mut Writer)) -> Vec<u8> {
    let mut w = Writer::new();
    f(&mut w);
    w.buf
}

fn setup() -> (tempfile::TempDir, State) {
    let d = tempfile::tempdir().unwrap();
    let mut s = State::new(d.path().into()).unwrap();
    assert_eq!(s.handle(&Label::Vestibulum, op::V_CREATE, &body(|w| { w.str("alice"); w.raw(&[1; 32]); })).status, status::OK);
    (d, s)
}

fn pw() -> Label {
    Label::Passwords { user: "alice".into(), persona: None }
}

/// A new sign-in from the Passwords window.
fn new(s: &mut State, site: &str, account: &str, value: &[u8]) -> [u8; 16] {
    let r = s.handle(&pw(), pw_op::PW_SET, &body(|w| { w.u8(1); w.str(site); w.str(account); w.u8(1); w.bytes(value); }));
    assert_eq!(r.status, status::OK, "new {site}");
    r.body.bytes().try_into().unwrap()
}

/// (id, recipient, account, flags) rows of a list answer.
fn rows(b: &[u8]) -> Vec<([u8; 16], String, String, u8)> {
    let mut r = Reader::new(b);
    let n = r.u32().unwrap();
    let _truncated = r.u8().unwrap();
    (0..n).map(|_| {
        let id = r.array::<16>().unwrap();
        let rcp = r.str(512).unwrap().to_string();
        let acct = r.str(512).unwrap().to_string();
        r.u64().unwrap();
        r.u64().unwrap();
        (id, rcp, acct, r.u8().unwrap())
    }).collect()
}

fn list(s: &mut State, op: u16) -> Vec<([u8; 16], String, String, u8)> {
    let r = s.handle(&pw(), op, &[]);
    assert_eq!(r.status, status::OK);
    rows(r.body.bytes())
}

fn web_courier(host: &str) -> Label {
    Label::Courier(CourierLabel {
        user: "alice".into(),
        persona: "web".into(),
        endpoint: Recipient::endpoint(Scheme::Https, host, 443, None).unwrap(),
    })
}

fn fill(s: &mut State, who: &Label, id: [u8; 16]) -> (u8, Vec<u8>) {
    let r = s.handle(who, cop::FILL, &body(|w| { w.u8(1); w.u8(cop::SOURCE_ITEM); w.raw(&id); }));
    (r.status, r.body.bytes().to_vec())
}

const ALL: [u16; 8] = [pw_op::PW_LIST, pw_op::PW_REVEAL, pw_op::PW_SET, pw_op::PW_DELETE, pw_op::PW_PASSKEYS, pw_op::PW_DELETE_PASSKEY, pw_op::PW_DELETED, pw_op::PW_RESTORE];

#[test]
fn only_passwords_gets_the_ops_and_passwords_gets_nothing_else() {
    let (_d, mut s) = setup();
    let id = new(&mut s, "https://mail.example.com", "ana", b"hunter2");
    let app = Label::App { user: "alice".into(), publisher: [7; 32], app_id: "org.atrium.passwords".into(), persona: None };
    for who in [Label::TrustedUi, app, Label::Vestibulum, web_courier("mail.example.com"), Label::Unknown] {
        for o in ALL {
            let r = s.handle(&who, o, &id);
            assert!(r.status != status::OK && r.body.bytes().is_empty(), "{who:?} op {o:#x}: {}", r.status);
        }
    }
    // Passwords can't fill a field, redeem a handle or use an app's ops.
    for o in [op::U_HANDLE, op::U_ACCOUNTS, op::LIST, op::RELEASE, cop::FILL, pw_op::LAST + 1] {
        assert_eq!(s.handle(&pw(), o, &id).status, status::DENIED, "op {o:#x}");
    }
    // Another persona's Passwords: not kept per persona yet, so nothing.
    let work = Label::Passwords { user: "alice".into(), persona: Some("work".into()) };
    assert_eq!(s.handle(&work, pw_op::PW_LIST, &[]).status, status::UNSUPPORTED);
    // Another person's: their own store, which is locked or missing.
    let bob = Label::Passwords { user: "bob".into(), persona: None };
    assert_eq!(s.handle(&bob, pw_op::PW_LIST, &[]).status, status::LOCKED);
}

#[test]
fn the_label_needs_the_system_grant_as_well_as_the_name_and_key() {
    let d = tempfile::tempdir().unwrap();
    let reg = d.path().join("registry");
    std::fs::write(&reg, format!("50001 alice org.atrium.passwords {}\n50002 alice org.atrium.passwords {}\n", "ab".repeat(32), "cd".repeat(32))).unwrap();
    fn yes(_: &str) -> bool { true }
    fn no(_: &str) -> bool { false }
    let mut r = Resolver { registry: reg, vestibulum_uid: None, ui_uid: None, allow_unsigned: false, courier_registry: None, web_broker: None, share_registry: None, file_manager: None, services: vec![],
        passwords: Some(PasswordsApp { publisher: [0xab; 32], app_id: "org.atrium.passwords".into(), granted: yes }) };
    assert_eq!(r.resolve(50001), Label::Passwords { user: "alice".into(), persona: None });
    assert!(matches!(r.resolve(50002), Label::App { .. }), "another key with the name is an ordinary app");
    r.passwords.as_mut().unwrap().granted = no;
    assert_eq!(r.resolve(50001), Label::Unknown, "named right, not granted by the system policy");
}

#[test]
fn show_waits_for_the_sheet_and_the_sheet_is_for_that_item_only() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana", b"pw-a");
    let b = new(&mut s, "https://bank.example.com", "bo", b"pw-b");
    let r = s.handle(&pw(), pw_op::PW_REVEAL, &a);
    assert_eq!((r.status, r.body.bytes().len()), (status::NEEDS_VERIFICATION, 0), "nothing before the sheet");
    // arcad's own words, from the store: the request names only an id.
    let (user, words) = s.verify_prompt(&pw(), pw_op::PW_REVEAL, &a).unwrap();
    assert_eq!((user.as_str(), words.as_str()), ("alice", "Show the password of \u{201c}ana\u{201d} for https://mail.example.com"));
    let r = s.handle_verified(&pw(), pw_op::PW_REVEAL, &a);
    assert_eq!((r.status, r.body.bytes()), (status::OK, &b"pw-a"[..]));
    // That yes was for that request: B, and A again, wait for their own.
    assert_eq!(s.handle(&pw(), pw_op::PW_REVEAL, &b).status, status::NEEDS_VERIFICATION);
    assert_eq!(s.handle(&pw(), pw_op::PW_REVEAL, &a).status, status::NEEDS_VERIFICATION);
    assert_eq!(s.handle(&pw(), pw_op::PW_REVEAL, &[9; 16]).status, status::DENIED, "no such item: no sheet");
    assert_eq!(s.verify_prompt(&pw(), pw_op::PW_REVEAL, &[9; 16]), None);
}

#[test]
fn a_new_site_for_an_existing_sign_in_needs_the_sheet() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana", b"pw-a");
    let mv = body(|w| { w.u8(0); w.raw(&a); w.str("https://evil.example.net"); w.str("ana"); w.u8(0); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &mv).status, status::NEEDS_VERIFICATION);
    let (_, words) = s.verify_prompt(&pw(), pw_op::PW_SET, &mv).unwrap();
    assert_eq!(words, "Use the password of \u{201c}ana\u{201d} for https://evil.example.net instead of https://mail.example.com");
    assert_eq!(fill(&mut s, &web_courier("evil.example.net"), a).0, status::DENIED, "not moved before the yes");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &mv).status, status::OK);
    assert_eq!(fill(&mut s, &web_courier("evil.example.net"), a).0, status::OK);
    assert_eq!(fill(&mut s, &web_courier("mail.example.com"), a).0, status::DENIED, "the old site has nothing");
    // A new password or account on the same site: no sheet.
    let same = body(|w| { w.u8(0); w.raw(&a); w.str("https://evil.example.net"); w.str("ana2"); w.u8(1); w.bytes(b"pw-new"); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &same).status, status::OK);
    assert_eq!(list(&mut s, pw_op::PW_LIST)[0].2, "ana2");
    // A site's sign-in can't become an app's.
    let to_app = body(|w| { w.u8(0); w.raw(&a); w.str(&format!("app:{}/org.example.mail", "07".repeat(32))); w.str("ana"); w.u8(0); });
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &to_app).status, status::MALFORMED);
    // Sites that can't hold a sign-in.
    for bad in ["http://mail.example.com", "https://co.uk", "mail.example.com"] {
        let b = body(|w| { w.u8(1); w.str(bad); w.str("x"); w.u8(2); });
        assert_eq!(s.handle(&pw(), pw_op::PW_SET, &b).status, status::MALFORMED, "{bad}");
    }
}

#[test]
fn delete_stops_the_courier_at_once_and_put_back_brings_it_back() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana", b"pw-a");
    let courier = web_courier("mail.example.com");
    assert_eq!(fill(&mut s, &courier, a).0, status::OK, "positive control");
    assert_eq!(s.handle(&pw(), pw_op::PW_DELETE, &a).status, status::NEEDS_VERIFICATION);
    assert_eq!(fill(&mut s, &courier, a).0, status::OK, "nothing deleted before the yes");
    let (_, words) = s.verify_prompt(&pw(), pw_op::PW_DELETE, &a).unwrap();
    assert_eq!(words, "Delete the sign-in \u{201c}ana\u{201d} for https://mail.example.com");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &a).status, status::OK);
    assert_eq!(fill(&mut s, &courier, a).0, status::DENIED, "the courier has nothing the moment it is deleted");
    assert!(list(&mut s, pw_op::PW_LIST).is_empty());
    let gone = list(&mut s, pw_op::PW_DELETED);
    assert_eq!(gone.iter().map(|r| (r.0, r.1.as_str(), r.2.as_str())).collect::<Vec<_>>(), vec![(a, "https://mail.example.com", "ana")]);
    assert_eq!(s.handle(&pw(), pw_op::PW_REVEAL, &a).status, status::DENIED, "a deleted item can't be shown");

    // Putting back gives a site the password again: a sheet too.
    assert_eq!(s.handle(&pw(), pw_op::PW_RESTORE, &a).status, status::NEEDS_VERIFICATION);
    assert_eq!(s.verify_prompt(&pw(), pw_op::PW_RESTORE, &a).unwrap().1, "Put back the sign-in \u{201c}ana\u{201d} for https://mail.example.com");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_RESTORE, &a).status, status::OK);
    assert_eq!(fill(&mut s, &courier, a).0, status::OK);
    assert!(list(&mut s, pw_op::PW_DELETED).is_empty());
}

#[test]
fn recently_deleted_is_erased_after_30_days() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana", b"pw-a");
    let b = new(&mut s, "https://bank.example.com", "bo", b"pw-b");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &a).status, status::OK);
    fn later() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + pw_op::KEEP_DELETED + 60 }
    fn sooner() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + pw_op::KEEP_DELETED - 3600 }
    s.clock = sooner;
    assert_eq!(list(&mut s, pw_op::PW_DELETED).len(), 1, "29 days on: still there");
    s.clock = later;
    assert!(list(&mut s, pw_op::PW_DELETED).is_empty(), "30 days on: gone");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_RESTORE, &a).status, status::DENIED);
    assert_eq!(list(&mut s, pw_op::PW_LIST).iter().map(|r| r.0).collect::<Vec<_>>(), vec![b], "the others stay");
}

#[test]
fn reused_passwords_are_flagged_without_the_window_seeing_any_value() {
    let (_d, mut s) = setup();
    new(&mut s, "https://a.example.com", "ana", b"same");
    new(&mut s, "https://b.example.com", "ana", b"same");
    new(&mut s, "https://c.example.com", "ana", b"other");
    let l = list(&mut s, pw_op::PW_LIST);
    let flag = |site: &str| l.iter().find(|r| r.1 == site).unwrap().3 & pw_op::REUSED;
    assert_eq!((flag("https://a.example.com"), flag("https://b.example.com"), flag("https://c.example.com")), (pw_op::REUSED, pw_op::REUSED, 0));
    let r = s.handle(&pw(), pw_op::PW_LIST, &[]);
    let raw = r.body.bytes();
    assert!(!raw.windows(4).any(|w| w == b"same") && !raw.windows(5).any(|w| w == b"other"), "no value on the wire");
}

#[test]
fn generated_and_app_sign_ins() {
    let (_d, mut s) = setup();
    let app = format!("app:{}/org.example.mail", "07".repeat(32));
    let r = s.handle(&pw(), pw_op::PW_SET, &body(|w| { w.u8(1); w.str(&app); w.str("ana"); w.u8(2); }));
    assert_eq!(r.status, status::OK);
    let id: [u8; 16] = r.body.bytes().try_into().unwrap();
    assert_eq!(r.body.bytes().len(), 16, "the id, never the generated value");
    let l = list(&mut s, pw_op::PW_LIST);
    assert_eq!((l[0].1.as_str(), l[0].2.as_str()), (app.as_str(), "ana"));
    let v = s.handle_verified(&pw(), pw_op::PW_REVEAL, &id);
    assert_eq!(v.body.bytes().len(), 23, "a generated password");
    // The app finds it as it would one it saved itself.
    let mail = Label::App { user: "alice".into(), publisher: [7; 32], app_id: "org.example.mail".into(), persona: None };
    let r = s.handle(&mail, op::LIST, &[]);
    assert_eq!(r.status, status::OK);
    assert!(r.body.bytes().windows(16).any(|w| w == id), "the app's own LIST names it");
    let r = s.handle(&pw(), pw_op::PW_PASSKEYS, &[]);
    assert_eq!((r.status, r.body.bytes()), (status::OK, &[0u8, 0, 0, 0, 0][..]), "no passkeys");
}

#[test]
fn passkeys_are_listed_and_deleted_after_the_sheet() {
    let (_d, mut s) = setup();
    let sig = Label::Service(arcad::passkey::SIGILLUM.into());
    let r = s.handle(&sig, arcad::proto::sigillum_op::P_CREATE, &body(|w| {
        w.str("alice"); w.str("example.com"); w.bytes(b"uh-1"); w.str("ana@example.com"); w.str("Ana"); w.u8(1);
    }));
    assert_eq!(r.status, status::OK);
    let id: [u8; 16] = r.body.bytes()[..16].try_into().unwrap();
    let r = s.handle(&pw(), pw_op::PW_PASSKEYS, &[]);
    let mut rd = Reader::new(r.body.bytes());
    assert_eq!(rd.u32().unwrap(), 1);
    assert_eq!(rd.u8().unwrap(), 0, "no more");
    assert_eq!(rd.array::<16>().unwrap(), id);
    assert_eq!(rd.str(255).unwrap(), "example.com");
    assert_eq!(s.handle(&pw(), pw_op::PW_DELETE_PASSKEY, &id).status, status::NEEDS_VERIFICATION);
    assert!(s.verify_prompt(&pw(), pw_op::PW_DELETE_PASSKEY, &id).unwrap().1.starts_with("Delete the passkey \u{201c}"));
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE_PASSKEY, &id).status, status::OK);
    assert_eq!(s.handle(&pw(), pw_op::PW_PASSKEYS, &[]).body.bytes(), &[0, 0, 0, 0, 0]);
    // A passkey id is no sign-in, and a sign-in id no passkey.
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &id).status, status::DENIED);
}

const MAIL: &str = "org.example.mail";

fn mail_app() -> Label {
    Label::App { user: "alice".into(), publisher: [7; 32], app_id: MAIL.into(), persona: None }
}

fn imap_courier() -> Label {
    Label::Courier(CourierLabel { user: "alice".into(), persona: arcad::courier::app_persona(&[7; 32], MAIL), endpoint: Recipient::endpoint(Scheme::Imaps, "imap.example.org", 993, None).unwrap() })
}

#[test]
fn an_apps_server_passwords_are_listed_and_a_delete_reaches_them() {
    let (_d, mut s) = setup();
    new(&mut s, "https://mail.example.org", "priya", b"one-password");
    // Mail keeps the same password for its IMAP server (as KEEP_FOR does).
    let r = s.handle(&mail_app(), op::STORE_FOR, &body(|w| {
        w.u16(1);
        w.u8(2);
        w.str("priya");
        arcad::proto::write_endpoint_scheme(w, Scheme::Imaps, "imap.example.org", 993);
        w.bytes(b"one-password");
    }));
    assert_eq!(r.status, status::OK);
    let imap: [u8; 16] = r.body.bytes().try_into().unwrap();
    let login = |s: &mut State| s.handle(&imap_courier(), cop::LOGIN, &body(|w| { w.u8(cop::SOURCE_ITEM); w.raw(&imap); })).status;
    assert_eq!(login(&mut s), status::OK, "positive control");
    let l = list(&mut s, pw_op::PW_LIST);
    let row = l.iter().find(|r| r.0 == imap).expect("the server's copy is listed");
    assert_eq!(row.1, "imaps://imap.example.org:993");
    assert_eq!(row.3 & (pw_op::APP_SERVER | pw_op::REUSED), pw_op::APP_SERVER | pw_op::REUSED, "and seen as the same password");
    assert_eq!(s.verify_prompt(&pw(), pw_op::PW_DELETE, &imap).unwrap().1, "Delete the sign-in \u{201c}priya\u{201d} for imaps://imap.example.org:993");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &imap).status, status::OK);
    assert_eq!(login(&mut s), status::DENIED, "Mail's courier has it no more");
    let gone = list(&mut s, pw_op::PW_DELETED);
    assert_eq!((gone[0].0, gone[0].3), (imap, pw_op::APP_SERVER));
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_RESTORE, &imap).status, status::OK);
    assert_eq!(login(&mut s), status::OK, "put back for the same server");
    // It stays that server's: no move to a site.
    let mv = body(|w| { w.u8(0); w.raw(&imap); w.str("https://imap.example.org"); w.str("priya"); w.u8(0); });
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &mv).status, status::MALFORMED);
    // Its own text keeps it where it is.
    let keep = body(|w| { w.u8(0); w.raw(&imap); w.str("imaps://imap.example.org:993"); w.str("priya2"); w.u8(0); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &keep).status, status::OK);
}

#[test]
fn the_sheets_words_are_arcads_own() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana\u{202e}moc.live", b"pw-a");
    let (_, words) = s.verify_prompt(&pw(), pw_op::PW_REVEAL, &a).unwrap();
    assert_eq!(words, "Show the password of \u{201c}anamoc.live\u{201d} for https://mail.example.com", "no direction change on the sheet");
    for to in ["https://evil.example\u{202e}moc.elpmaxe", "https://EVIL.example", "the bank you trust", "https://evil.example/x"] {
        let mv = body(|w| { w.u8(0); w.raw(&a); w.str(to); w.str("ana"); w.u8(0); });
        assert_eq!(s.verify_prompt(&pw(), pw_op::PW_SET, &mv), None, "no sheet for {to:?}");
        assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &mv).status, status::MALFORMED);
    }
    // A site written another way is shown as arcad spells it.
    let mv = body(|w| { w.u8(0); w.raw(&a); w.str("https://new.example:443"); w.str("ana"); w.u8(0); });
    assert_eq!(s.verify_prompt(&pw(), pw_op::PW_SET, &mv).unwrap().1, "Use the password of \u{201c}anamoc.live\u{201d} for https://new.example instead of https://mail.example.com");
}

#[test]
fn a_new_password_keeps_the_old_one_in_recently_deleted() {
    let (_d, mut s) = setup();
    let a = new(&mut s, "https://mail.example.com", "ana", b"old-pw");
    let set = body(|w| { w.u8(0); w.raw(&a); w.str("https://mail.example.com"); w.str("ana"); w.u8(1); w.bytes(b"new-pw"); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &set).status, status::OK);
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_REVEAL, &a).body.bytes(), b"new-pw");
    let gone = list(&mut s, pw_op::PW_DELETED);
    assert_eq!(gone.iter().map(|r| (r.1.as_str(), r.2.as_str())).collect::<Vec<_>>(), vec![("https://mail.example.com", "ana")]);
    let old = gone[0].0;
    assert_ne!(old, a);
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_RESTORE, &old).status, status::OK);
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_REVEAL, &old).body.bytes(), b"old-pw", "the old password, back as its own sign-in");
    // Generating one does the same.
    let gen = body(|w| { w.u8(0); w.raw(&a); w.str("https://mail.example.com"); w.str("ana"); w.u8(2); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &gen).status, status::OK);
    assert_eq!(list(&mut s, pw_op::PW_DELETED).len(), 1);
}

#[test]
fn any_change_to_a_verify_each_use_sign_in_waits_for_the_sheet() {
    let (_d, mut s) = setup();
    // The app saves it as verify-each-use (class 3).
    let r = s.handle(&mail_app(), op::STORE, &body(|w| { w.u16(1); w.u8(3); w.str("ana"); w.bytes(b"pw"); }));
    assert_eq!(r.status, status::OK);
    let id: [u8; 16] = r.body.bytes().try_into().unwrap();
    let app = format!("app:{}/{MAIL}", "07".repeat(32));
    let l = list(&mut s, pw_op::PW_LIST);
    assert_eq!(l[0].3 & pw_op::VERIFY_EACH_USE, pw_op::VERIFY_EACH_USE);
    let rename = body(|w| { w.u8(0); w.raw(&id); w.str(&app); w.str("ana2"); w.u8(0); });
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &rename).status, status::NEEDS_VERIFICATION);
    assert_eq!(s.verify_prompt(&pw(), pw_op::PW_SET, &rename).unwrap().1, format!("Change the sign-in \u{201c}ana\u{201d} for {app}"));
    assert_eq!(list(&mut s, pw_op::PW_LIST)[0].2, "ana", "unchanged before the yes");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &rename).status, status::OK);
    assert_eq!(list(&mut s, pw_op::PW_LIST)[0].2, "ana2");
}

#[test]
fn a_full_recently_deleted_lets_the_oldest_go() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NOW: AtomicU64 = AtomicU64::new(2_000_000_000);
    fn tick() -> u64 { NOW.fetch_add(1, Ordering::Relaxed) }
    let (_d, mut s) = setup();
    s.clock = tick;
    s.keep_deleted_max = 8;
    let mut ids = Vec::new();
    for i in 0..10 {
        let id = new(&mut s, "https://a.example.com", &format!("x{i}"), b"v");
        assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &id).status, status::OK, "delete {i}");
        ids.push(id);
    }
    let gone: Vec<[u8; 16]> = list(&mut s, pw_op::PW_DELETED).into_iter().map(|r| r.0).collect();
    assert_eq!(gone.len(), 8);
    assert!(!gone.contains(&ids[0]) && !gone.contains(&ids[1]), "the two oldest went for good");
    assert!(ids[2..].iter().all(|i| gone.contains(i)));
}

#[test]
fn unverified_overwrites_never_erase_anything() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NOW: AtomicU64 = AtomicU64::new(2_000_000_000);
    fn tick() -> u64 { NOW.fetch_add(1, Ordering::Relaxed) }
    let (_d, mut s) = setup();
    s.clock = tick;
    s.keep_deleted_max = 2;
    let a = new(&mut s, "https://mail.example.com", "ana", b"original");
    let b = new(&mut s, "https://bank.example.com", "bo", b"pw-b");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &b).status, status::OK, "a real delete");
    let set = |v: &[u8]| body(|w| { w.u8(0); w.raw(&a); w.str("https://mail.example.com"); w.str("ana"); w.u8(1); w.bytes(v); });
    for v in [&b"two"[..], b"three", b"four"] {
        assert_eq!(s.handle(&pw(), pw_op::PW_SET, &set(v)).status, status::OK);
    }
    let gone = list(&mut s, pw_op::PW_DELETED);
    assert_eq!(gone.len(), 2, "the deleted sign-in and one previous value");
    assert!(gone.iter().any(|r| r.0 == b), "the real delete is still there");
    let prev = gone.iter().find(|r| r.0 != b).unwrap().0;
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_RESTORE, &prev).status, status::OK);
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_REVEAL, &prev).body.bytes(), b"original", "the first previous value is the one kept");
    // Now full again only if a new copy would push one out: that asks.
    let c = new(&mut s, "https://c.example.com", "cy", b"pw-c");
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &c).status, status::OK);
    assert_eq!(list(&mut s, pw_op::PW_DELETED).len(), 2);
    assert_eq!(s.handle(&pw(), pw_op::PW_SET, &set(b"five")).status, status::NEEDS_VERIFICATION, "would erase: the sheet first");
    let (_, words) = s.verify_prompt(&pw(), pw_op::PW_SET, &set(b"five")).unwrap();
    assert!(words.ends_with("Recently deleted is full, so the oldest item in it is erased"), "{words}");
    assert_eq!(list(&mut s, pw_op::PW_DELETED).len(), 2);
    assert_eq!(s.handle_verified(&pw(), pw_op::PW_SET, &set(b"five")).status, status::OK);
    let after: Vec<[u8; 16]> = list(&mut s, pw_op::PW_DELETED).into_iter().map(|r| r.0).collect();
    assert!(!after.contains(&b) && after.contains(&c), "after the yes, the oldest went");
}

/// (id, created) of every row of a full listing read page by page,
/// calling `between` after each page.
fn all_pages(s: &mut State, op: u16, mut between: impl FnMut(&mut State, usize)) -> (Vec<[u8; 16]>, usize) {
    let mut seen = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    let mut pages = 0;
    loop {
        let r = s.handle(&pw(), op, after.as_deref().unwrap_or(&[]));
        assert_eq!(r.status, status::OK);
        assert!(r.body.bytes().len() < arcad::proto::MAX_FRAME, "fits one frame");
        let mut rd = Reader::new(r.body.bytes());
        let n = rd.u32().unwrap() as usize;
        let more = rd.u8().unwrap() != 0;
        let mut last = None;
        for _ in 0..n {
            let id = rd.array::<16>().unwrap();
            rd.str(512).unwrap();
            rd.str(512).unwrap();
            let created = rd.u64().unwrap();
            rd.u64().unwrap();
            rd.u8().unwrap();
            seen.push(id);
            last = Some((created, id));
        }
        pages += 1;
        between(s, pages);
        if !more {
            return (seen, pages);
        }
        let (c, id) = last.unwrap();
        after = Some([c.to_le_bytes().as_slice(), &id].concat());
        assert!(pages < 100);
    }
}

#[test]
fn long_lists_come_in_pages_that_fit_a_frame() {
    let (_d, mut s) = setup();
    let long = "a".repeat(200);
    let mut ids = Vec::new();
    for i in 0..400 {
        ids.push(new(&mut s, &format!("https://s{i}.example.com"), &format!("{long}{i}"), b"v"));
    }
    let (mut seen, pages) = all_pages(&mut s, pw_op::PW_LIST, |_, _| {});
    assert!(pages > 1, "{pages} pages");
    // A row of the first page (the list is by (created, id), not by when
    // it was made: rows made in one second come in id order).
    let gone = seen[0];
    let mut want = ids.clone();
    want.sort();
    seen.sort();
    assert_eq!(seen, want, "every row once");
    // A delete between pages moves no other row.
    let (mut seen, _) = all_pages(&mut s, pw_op::PW_LIST, |s, page| {
        if page == 1 {
            assert_eq!(s.handle_verified(&pw(), pw_op::PW_DELETE, &gone).status, status::OK);
        }
    });
    assert!(seen.contains(&gone), "it was on the first page");
    seen.sort();
    assert_eq!(seen, want, "nothing skipped or repeated");
    assert_eq!(s.handle(&pw(), pw_op::PW_LIST, &[1, 2, 3]).status, status::MALFORMED);
}
