//! Passwords against a real arcad (its `State` served over a socket pair,
//! with a stand-in for Sigillum's sheet), and the window headless: what it
//! asks arcad, what it shows, and when a shown password goes.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arca_passwords::arca::{Arca, Fail};
use arca_passwords::ui::{Action, Effect, Msg, PasswordsView, Run};
use arca_passwords::{Secret, SHOW_FOR};
use arca_store::codec::Writer;
use arcad::label::Label;
use arcad::proto::{op, status};
use arcad::server::State;
use arcad::verify::Verify;
use pergola::node::Node;
use pergola::App;

/// Sigillum's sheet: says yes or no, and keeps what it was asked.
struct Sheet {
    yes: AtomicBool,
    asked: Mutex<Vec<String>>,
}

impl Verify for Sheet {
    fn verify(&self, _user: &str, description: &str) -> bool {
        self.asked.lock().unwrap().push(description.to_string());
        self.yes.load(Ordering::SeqCst)
    }
}

struct Arcad {
    _dir: tempfile::TempDir,
    sheet: Arc<Sheet>,
    client: Arca<UnixStream>,
}

fn arcad() -> Arcad {
    let dir = tempfile::tempdir().unwrap();
    let mut s = State::new(dir.path().into()).unwrap();
    let mut w = Writer::new();
    w.str("alice");
    w.raw(&[1; 32]);
    assert_eq!(s.handle(&Label::Vestibulum, op::V_CREATE, &w.buf).status, status::OK);
    let state = Arc::new(Mutex::new(s));
    let sheet = Arc::new(Sheet { yes: AtomicBool::new(true), asked: Mutex::new(Vec::new()) });
    let (ours, theirs) = UnixStream::pair().unwrap();
    {
        let (state, sheet) = (state.clone(), sheet.clone());
        std::thread::spawn(move || {
            let label = Label::Passwords { user: "alice".into(), persona: None };
            let _ = arcad::serve_conn_with(theirs, &label, &state, Some(&*sheet));
        });
    }
    Arcad { _dir: dir, sheet, client: Arca::over(ours) }
}

#[test]
fn the_window_s_requests_against_arcad() {
    let mut a = arcad();
    let id = a.client.set(None, "https://mail.example.com", "ana", false).unwrap();
    let (list, more) = a.client.list().unwrap();
    assert!(!more);
    assert_eq!((list[0].id, list[0].site.as_str(), list[0].account.as_str()), (id, "https://mail.example.com", "ana"));
    assert!(a.sheet.asked.lock().unwrap().is_empty(), "listing and a new strong password ask nothing");

    let shown = a.client.reveal(&id).unwrap();
    assert_eq!(shown.as_ref().len(), 23, "Arca made a strong password");
    assert_eq!(a.sheet.asked.lock().unwrap().last().unwrap(), "Show the password of \u{201c}ana\u{201d} for https://mail.example.com");
    a.sheet.yes.store(false, Ordering::SeqCst);
    assert!(matches!(a.client.reveal(&id), Err(Fail::Status(status::NEEDS_VERIFICATION))), "no on the sheet: nothing");
    assert!(matches!(a.client.delete(&id), Err(Fail::Status(status::NEEDS_VERIFICATION))));
    assert_eq!(a.client.list().unwrap().0.len(), 1, "not deleted");
    a.sheet.yes.store(true, Ordering::SeqCst);
    a.client.delete(&id).unwrap();
    assert!(a.client.list().unwrap().0.is_empty());
    assert_eq!(a.client.deleted().unwrap().0[0].id, id);
    a.client.restore(&id).unwrap();
    assert_eq!(a.client.list().unwrap().0[0].id, id);
    // A new strong password for it keeps the old one in Recently deleted.
    let old = a.client.reveal(&id).unwrap();
    a.client.set(Some(&id), "https://mail.example.com", "ana", true).unwrap();
    assert_ne!(a.client.reveal(&id).unwrap().as_ref(), old.as_ref());
    assert_eq!(a.client.deleted().unwrap().0.len(), 1);
    assert_eq!(a.client.passkeys().unwrap(), (vec![], false));
}

#[test]
fn a_long_list_is_read_in_full() {
    let mut a = arcad();
    let long = "a".repeat(200);
    for i in 0..300 {
        a.client.set(None, &format!("https://s{i}.example.com"), &format!("{long}{i}"), false).unwrap();
    }
    let (list, more) = a.client.list().unwrap();
    assert_eq!((list.len(), more), (300, false), "more than one frame's worth");
}

struct Rig {
    copied: Arc<Mutex<Vec<Vec<u8>>>>,
    view: PasswordsView,
    app: App<PasswordsView>,
    run: Run,
    effects: Vec<Effect>,
}

fn entry(id: u8, site: &str, account: &str, flags: u8) -> arca_passwords::Entry {
    arca_passwords::Entry {
        id: [id; 16],
        site: site.into(),
        account: account.into(),
        created: 1_766_300_000,
        updated: 1_766_300_000,
        reused: flags & 1 != 0,
        verify_each_use: flags & 2 != 0,
        app_server: flags & 4 != 0,
    }
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let copied = Arc::new(Mutex::new(Vec::new()));
        let c = copied.clone();
        let copier: arca_passwords::ui::Copier = Arc::new(move |b: &[u8]| {
            c.lock().unwrap().push(b.to_vec());
            Ok(())
        });
        let view = PasswordsView::new((900.0, 600.0), dirty.clone(), copier);
        let app = App::new_with_flag(view.clone(), dirty);
        let mut run = Run::new(view.clone());
        let effects = run.msg(Msg::Listed(Ok((
            vec![
                entry(1, "https://mail.example.com", "ana", 1),
                entry(2, "https://bank.example.com", "bo", 1),
                entry(3, "imaps://imap.example.org:993", "priya", 4),
            ],
            false,
        ))));
        let mut r = Rig { copied, view, app, run, effects };
        r.frame();
        r
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.effects.extend(self.run.action(a));
        }
        self.app.tick();
    }

    fn act(&mut self, a: Action) {
        self.effects.extend(self.run.action(a));
        self.frame();
    }

    fn texts(&self) -> Vec<String> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { content, .. } => Some(content.clone()),
            _ => None,
        }).collect()
    }

    fn says(&self, words: &str) -> bool {
        self.texts().iter().any(|t| t.contains(words))
    }
}

#[test]
fn rows_status_and_an_app_s_server() {
    let mut r = Rig::new();
    assert!(r.says("bank.example.com") && r.says("mail.example.com") && r.says("imaps://imap.example.org:993"));
    assert!(r.says("3 sign-ins · 2 reused"), "{:?}", r.texts());
    r.act(Action::Select([3; 16]));
    assert!(r.says("signs that app out"), "{:?}", r.texts());
    r.act(Action::Select([9; 16]));
    assert_eq!(r.run.book.selected, Some([3; 16]), "no such row: selection stays");
}

#[test]
fn a_shown_password_goes_after_30_seconds_on_hide_and_when_hidden() {
    let mut r = Rig::new();
    r.act(Action::Select([1; 16]));
    assert!(!r.says("pw-ana"));
    assert!(r.says("••••••••"));
    r.act(Action::Show);
    assert_eq!(r.effects.pop(), Some(Effect::Reveal([1; 16])));
    r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw-ana").unwrap()) }));
    r.frame();
    assert!(r.says("pw-ana"), "shown after arcad's yes");
    let t0 = Instant::now();
    r.run.tick(t0 + SHOW_FOR - Duration::from_secs(1));
    r.frame();
    assert!(r.says("pw-ana"));
    r.run.tick(t0 + SHOW_FOR + Duration::from_secs(1));
    r.frame();
    assert!(!r.says("pw-ana") && r.run.book.shown.is_none() && r.view.secret.lock().unwrap().is_none(), "gone after 30 s");

    for leave in [Action::Hide, Action::Select([2; 16]), Action::Tab(2)] {
        r.act(Action::Tab(0));
        r.act(Action::Select([1; 16]));
        r.act(Action::Show);
        r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw-ana").unwrap()) }));
        r.frame();
        assert!(r.says("pw-ana"));
        r.act(leave.clone());
        assert!(!r.says("pw-ana") && r.view.secret.lock().unwrap().is_none(), "{leave:?} lets it go");
    }

    r.act(Action::Tab(0));
    r.act(Action::Select([1; 16]));
    r.act(Action::Show);
    r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw-ana").unwrap()) }));
    r.frame();
    r.run.hidden();
    r.frame();
    assert!(!r.says("pw-ana") && r.view.secret.lock().unwrap().is_none(), "the window hidden lets it go");
}

#[test]
fn a_password_that_isn_t_text_is_not_drawn_as_one() {
    let mut r = Rig::new();
    r.act(Action::Select([1; 16]));
    r.act(Action::Show);
    r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw\xff\xfe").unwrap()) }));
    r.frame();
    assert!(r.says("Can't be shown here") && !r.texts().iter().any(|t| t.contains('\u{fffd}') || t.contains("pw")), "{:?}", r.texts());
}

#[test]
fn an_answer_for_another_row_is_dropped() {
    let mut r = Rig::new();
    r.act(Action::Select([1; 16]));
    r.act(Action::Show);
    r.act(Action::Select([2; 16]));
    r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw-ana").unwrap()) }));
    r.frame();
    assert!(!r.says("pw-ana") && r.run.book.shown.is_none(), "the sheet's answer came after the person moved on");
}

#[test]
fn new_edit_delete_and_put_back_send_what_arcad_needs() {
    let mut r = Rig::new();
    r.effects.clear();
    r.act(Action::New);
    r.view.site.set(pergola::text_edit::TextEdit::new("Shop.Example.com"));
    r.view.account.set(pergola::text_edit::TextEdit::new("cy"));
    r.act(Action::Save);
    assert_eq!(r.effects.pop(), Some(Effect::Set { id: None, site: "https://shop.example.com".into(), account: "cy".into(), strong: true }));

    // An app's server keeps its own text, so it stays that server's.
    r.act(Action::Select([3; 16]));
    r.act(Action::Edit);
    r.view.account.set(pergola::text_edit::TextEdit::new("priya2"));
    r.act(Action::Save);
    assert_eq!(r.effects.pop(), Some(Effect::Set { id: Some([3; 16]), site: "imaps://imap.example.org:993".into(), account: "priya2".into(), strong: false }));

    r.act(Action::Select([1; 16]));
    r.act(Action::Delete);
    assert_eq!(r.effects.pop(), Some(Effect::Delete([1; 16])));
    assert_eq!(r.run.msg(Msg::Done(Ok("Moved to Recently Deleted".into()))), vec![Effect::Refresh]);

    r.run.msg(Msg::DeletedListed(Ok((vec![entry(1, "https://mail.example.com", "ana", 0)], false))));
    r.act(Action::Tab(2));
    r.act(Action::Select([1; 16]));
    let before = r.effects.len();
    r.act(Action::Delete);
    assert_eq!(r.effects.len(), before, "Delete does nothing in Recently Deleted");
    r.act(Action::Restore);
    assert_eq!(r.effects.pop(), Some(Effect::Restore([1; 16])));
}

#[test]
fn copy_is_only_of_a_shown_password_and_marked_sensitive_by_the_copier() {
    use pergola::event::{Event, Key, KeyEventKind, Modifiers};
    let mut r = Rig::new();
    let ctrl_c = Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers { ctrl: true, ..Modifiers::default() }, chars: "c".into() };
    r.act(Action::Select([1; 16]));
    assert!(!r.view.key(&ctrl_c), "nothing shown: Ctrl+C isn't Passwords'");
    assert!(r.copied.lock().unwrap().is_empty());
    r.act(Action::Show);
    r.effects.extend(r.run.msg(Msg::Revealed { id: [1; 16], got: Ok(Secret::from_slice(b"pw-ana").unwrap()) }));
    r.frame();
    assert!(r.view.key(&ctrl_c));
    r.frame();
    assert_eq!(r.copied.lock().unwrap().as_slice(), &[b"pw-ana".to_vec()]);
    assert!(r.says("Copied"), "{:?}", r.texts());
    r.act(Action::Hide);
    assert!(!r.view.key(&ctrl_c), "hidden: nothing to copy");
    assert_eq!(r.copied.lock().unwrap().len(), 1);
}

#[test]
fn a_link_opens_the_window_on_its_sign_in_and_shows_nothing() {
    assert_eq!(arca_passwords::item_link(&arca_passwords::link_for(&[2; 16])), Some([2; 16]));
    assert_eq!(arca_passwords::item_link("ORG.ATRIUM.PASSWORDS:item/02020202020202020202020202020202"), Some([2; 16]));
    for bad in ["org.atrium.passwords:item/0202", "org.atrium.passwords:show/02020202020202020202020202020202",
                "mailto:item/02020202020202020202020202020202", "org.atrium.passwords:item/02020202020202020202020202020202x", ""] {
        assert_eq!(arca_passwords::item_link(bad), None, "{bad}");
    }
    let mut r = Rig::new();
    r.act(Action::Tab(2));
    r.effects.clear();
    r.effects.extend(r.run.msg(Msg::Opened([2; 16])));
    r.frame();
    assert_eq!(r.effects, vec![Effect::Refresh], "read again first");
    assert_eq!(r.run.book.tab, arca_passwords::Tab::SignIns);
    // The fresh list has it: chosen, nothing shown, nothing asked of arcad.
    r.effects.clear();
    r.effects.extend(r.run.msg(Msg::Listed(Ok((vec![entry(1, "https://mail.example.com", "ana", 0), entry(2, "https://bank.example.com", "bo", 0)], false)))));
    r.frame();
    assert_eq!(r.run.book.selected, Some([2; 16]));
    assert!(r.run.book.shown.is_none() && r.effects.is_empty());
    assert!(r.says("Show or Copy it here"), "{:?}", r.texts());
    // One it doesn't have: said so, nothing chosen.
    r.act(Action::Select([1; 16]));
    r.effects.extend(r.run.msg(Msg::Opened([7; 16])));
    r.effects.extend(r.run.msg(Msg::Listed(Ok((vec![entry(1, "https://mail.example.com", "ana", 0)], false)))));
    r.frame();
    assert!(r.says("isn't here"), "{:?}", r.texts());
}
