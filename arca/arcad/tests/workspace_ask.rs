//! A workspace's asks, relayed by portcullisd (passwords.md §12.1): only
//! root's envelope carries them, the person and persona come from it, and
//! arcad lets a workspace list, make a new sign-in with a password Arca
//! makes, and delete after the sheet, and nothing else.

use arca_store::codec::{Reader, Writer};
use arcad::label::Label;
use arcad::proto::{op, pw_op, status, ws_op};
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

fn ask(persona: &str, op: u16, inner: &[u8]) -> Vec<u8> {
    body(|w| { w.str("alice"); w.str(persona); w.str("scratch"); w.u16(op); w.raw(inner); })
}

fn pw() -> Label {
    Label::Passwords { user: "alice".into(), persona: None }
}

fn new_site(s: &mut State, site: &str) -> [u8; 16] {
    let r = s.handle(&pw(), pw_op::PW_SET, &body(|w| { w.u8(1); w.str(site); w.str("ana"); w.u8(1); w.bytes(b"pw"); }));
    r.body.bytes().try_into().unwrap()
}

#[test]
fn only_root_relays_and_the_workspace_gets_three_things() {
    let (_d, mut s) = setup();
    let a = new_site(&mut s, "https://mail.example.com");
    let root = Label::PrintBroker;
    let list = ask("personal", pw_op::PW_LIST, &[]);
    let r = s.handle(&root, ws_op::WS_ASK, &list);
    assert_eq!(r.status, status::OK);
    assert_eq!(Reader::new(r.body.bytes()).u32().unwrap(), 1);
    // Nobody else's envelope is taken.
    let app = Label::App { user: "alice".into(), publisher: [7; 32], app_id: "org.atrium.terminal".into(), persona: None };
    for who in [app, pw(), Label::TrustedUi, Label::Service("portcullisd".into()), Label::PrintWorker] {
        let r = s.handle(&who, ws_op::WS_ASK, &list);
        assert!(r.status != status::OK && r.body.bytes().is_empty(), "{who:?}");
    }
    // Show, Put Back, a site change, a typed password, passkeys: no.
    let mv = body(|w| { w.u8(0); w.raw(&a); w.str("https://evil.example"); w.str("ana"); w.u8(0); });
    let typed = body(|w| { w.u8(1); w.str("https://x.example.com"); w.str("ana"); w.u8(1); w.bytes(b"chosen"); });
    for (o, b) in [(pw_op::PW_REVEAL, a.to_vec()), (pw_op::PW_RESTORE, a.to_vec()), (pw_op::PW_SET, mv), (pw_op::PW_SET, typed), (pw_op::PW_PASSKEYS, vec![]), (op::LIST, vec![])] {
        assert_eq!(s.handle_verified(&root, ws_op::WS_ASK, &ask("personal", o, &b)).status, status::DENIED, "op {o:#x}");
    }
    // A new sign-in with a password Arca makes.
    let gen = body(|w| { w.u8(1); w.str("https://shop.example.com"); w.str("cy"); w.u8(2); });
    let r = s.handle(&root, ws_op::WS_ASK, &ask("personal", pw_op::PW_SET, &gen));
    assert_eq!((r.status, r.body.bytes().len()), (status::OK, 16), "the id, never the value");
    // Delete: arcad's sheet, naming the workspace.
    let del = ask("personal", pw_op::PW_DELETE, &a);
    assert_eq!(s.handle(&root, ws_op::WS_ASK, &del).status, status::NEEDS_VERIFICATION);
    let (user, words) = s.verify_prompt(&root, ws_op::WS_ASK, &del).unwrap();
    assert_eq!((user.as_str(), words.as_str()), ("alice", "Workspace \u{201c}scratch\u{201d} asks: Delete the sign-in \u{201c}ana\u{201d} for https://mail.example.com"));
    assert_eq!(s.handle_verified(&root, ws_op::WS_ASK, &del).status, status::OK);
    assert_eq!(s.handle(&pw(), pw_op::PW_DELETED, &[]).body.bytes()[..4], 1u32.to_le_bytes(), "in Recently deleted");
}

#[test]
fn the_envelope_is_checked_and_names_the_persona() {
    let (_d, mut s) = setup();
    let root = Label::PrintBroker;
    assert_eq!(s.handle(&root, ws_op::WS_ASK, &ask("work", pw_op::PW_LIST, &[])).status, status::UNSUPPORTED, "not per persona yet");
    for bad in [
        body(|w| { w.str("alice"); w.str("personal"); w.str("../x"); w.u16(pw_op::PW_LIST); }),
        body(|w| { w.str("Alice!"); w.str("personal"); w.str("scratch"); w.u16(pw_op::PW_LIST); }),
        body(|w| { w.str("alice"); w.str(""); w.str("scratch"); w.u16(pw_op::PW_LIST); }),
        body(|w| { w.str("alice"); w.str("personal"); w.str("scratch"); }),
    ] {
        assert_eq!(s.handle(&root, ws_op::WS_ASK, &bad).status, status::MALFORMED);
    }
    // An envelope inside an envelope is no way round the policy.
    let inner = ask("personal", pw_op::PW_LIST, &[]);
    assert_eq!(s.handle(&root, ws_op::WS_ASK, &ask("personal", ws_op::WS_ASK, &inner)).status, status::DENIED);
}

/// The Terminal's side (arca-pass) speaks arcad's wire: its constants, the
/// bodies it sends, the list it reads, and the site spelling it shows.
#[test]
fn arca_pass_matches_arcad() {
    use arca_pass::{canonical_site, parse_list, wire, PassOp};
    assert_eq!((wire::PW_LIST, wire::PW_SET, wire::PW_DELETE), (pw_op::PW_LIST, pw_op::PW_SET, pw_op::PW_DELETE));
    assert_eq!((wire::REUSED, wire::VERIFY_EACH_USE, wire::APP_SERVER, wire::MAX_LIST), (pw_op::REUSED, pw_op::VERIFY_EACH_USE, pw_op::APP_SERVER, pw_op::MAX_LIST));
    assert_eq!((wire::HOST, wire::ACCOUNT, wire::APP_ID, wire::OK), (arca_store::model::caps::HOST, arca_store::model::caps::ACCOUNT, arca_store::model::caps::APP_ID, status::OK));

    let (_d, mut s) = setup();
    let root = Label::PrintBroker;
    let a = new_site(&mut s, "https://mail.example.com");
    // `new` as the Terminal sends it.
    let op = PassOp::parse(b"new https://shop.example.com:8443 cy@example.com").unwrap();
    let (code, b) = op.request().unwrap();
    let r = s.handle(&root, ws_op::WS_ASK, &ask("personal", code, &b));
    assert_eq!((r.status, r.body.bytes().len()), (status::OK, 16));
    // `list` as the Terminal reads it.
    let (code, b) = PassOp::List { json: false }.request().unwrap();
    let r = s.handle(&root, ws_op::WS_ASK, &ask("personal", code, &b));
    assert_eq!(r.status, status::OK);
    let (rows, more) = parse_list(r.body.bytes()).expect("arca-pass reads arcad's list");
    assert!(!more);
    let mut sites: Vec<_> = rows.iter().map(|r| (r.site.as_str(), r.account.as_str())).collect();
    sites.sort();
    assert_eq!(sites, [("https://mail.example.com", "ana"), ("https://shop.example.com:8443", "cy@example.com")]);
    assert!(rows.iter().any(|r| r.id == a));
    // `delete` as the Terminal sends it reaches the sheet.
    let (code, b) = PassOp::Delete(a).request().unwrap();
    assert_eq!(s.handle(&root, ws_op::WS_ASK, &ask("personal", code, &b)).status, status::NEEDS_VERIFICATION);

    // What the Terminal shows for a site is what arcad saves.
    let app = format!("app:{}/org.example.app", "0f".repeat(32));
    for w in ["https://example.org", "example.org", "https://example.org:443", "a.example:8443", "https://EXAMPLE.org", "com", "https://co.uk",
              "https://1.2.3.4", "https://a..b", "https://-a.org", "https://a.org:0", "http://a.org", app.as_str(), "app:00/x", "https://a.org/x"] {
        let arcad = arcad::server::passwords::parse_recipient(w).and_then(|r| arcad::server::passwords::recipient_text(&r));
        if let Some(t) = &arcad {
            assert_eq!(canonical_site(w).as_ref(), Some(t), "{w}");
        }
        // The Terminal's spelling is one arcad saves unchanged, or refuses
        // (public suffixes): never a different site.
        if let Some(c) = canonical_site(w) {
            let back = arcad::server::passwords::parse_recipient(&c).and_then(|r| arcad::server::passwords::recipient_text(&r));
            assert!(back.is_none() || back.as_ref() == Some(&c), "{w} -> {c} -> {back:?}");
        }
    }
}
