//! Contacts' window headless (contacts.md §5): the list fills from Album,
//! a click opens a card, Edit and Save go through Album's checks, a bad
//! line is named, search, delete and put back, and the one accent action.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use album::store::Store;
use album::wire::answer;
use atrium_contacts::ui::{Action, ContactsView, Effect, Msg, Run};
use pergola::event::Event;
use pergola::geom::Point;
use pergola::node::Node;
use pergola::App;

struct Rig {
    _d: tempfile::TempDir,
    store: Store,
    view: ContactsView,
    app: App<ContactsView>,
    run: Run,
    picks: Vec<Effect>,
}

impl Rig {
    fn with(names: &[(&str, &str, &str)]) -> Rig {
        let d = tempfile::tempdir().unwrap();
        let mut store = Store::open(d.path()).unwrap();
        for (g, f, e) in names {
            let mut c = album::card::Card { given: (*g).into(), family: (*f).into(), ..Default::default() };
            if !e.is_empty() {
                c.emails.push(album::card::Labeled { label: String::new(), value: (*e).into() });
            }
            store.put(c).unwrap();
        }
        let dirty = Arc::new(AtomicBool::new(true));
        let view = ContactsView::new((960.0, 640.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let (run, first) = Run::new(view.clone());
        let mut r = Rig { _d: d, store, view, app, run, picks: Vec::new() };
        r.effects(first);
        r.frame();
        r
    }

    /// Run what the binary's worker would, at once, answers included.
    fn effects(&mut self, es: Vec<Effect>) {
        let mut q = es;
        while !q.is_empty() {
            let mut next = Vec::new();
            for e in q {
                match e {
                    Effect::Album { req, why } => {
                        let got = Ok(answer(&mut self.store, req, 1000));
                        next.extend(self.run.msg(Msg::Album { why, got }));
                    }
                    other => self.picks.push(other),
                }
            }
            q = next;
        }
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            let es = self.run.action(a);
            self.effects(es);
        }
        let es = self.run.tick();
        self.effects(es);
        self.app.tick();
        self.app.tick();
    }

    fn act(&mut self, a: Action) {
        let es = self.run.action(a);
        self.effects(es);
        self.frame();
    }

    fn names(&self) -> Vec<String> {
        self.view.shown.read(|s| s.rows.iter().map(|r| r.name.clone()).collect())
    }

    fn says(&self, words: &str) -> bool {
        self.app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains(words)))
    }

    fn click_text(&mut self, words: &str) {
        let at = self.app.tree().iter().find_map(|(_, n)| match n {
            Node::Text { rect, content, .. } if content == words => Some(Point::new(rect.x() + 2.0, rect.y() + rect.h() / 2.0)),
            _ => None,
        }).unwrap_or_else(|| panic!("no {words:?} on screen"));
        self.app.handle_event(Event::PointerDown { at });
        self.app.handle_event(Event::PointerUp { at });
        self.frame();
    }

    fn type_in_editor(&self, text: &str) {
        let b = self.view.shown.read(|s| s.editor.as_ref().map(|e| e.0.clone())).expect("editing");
        b.update(|b| {
            b.set_selections(vec![pergola::code::Selection { anchor: 0, head: b.len_chars(), goal: None }], 0);
            b.insert(text);
        });
    }
}

#[test]
fn the_list_fills_and_a_click_on_a_name_opens_its_card() {
    let mut r = Rig::with(&[("Grace", "Hopper", "grace@example.org"), ("Ada", "Lovelace", "ada@example.org")]);
    assert_eq!(r.names(), ["Grace Hopper", "Ada Lovelace"], "family-name order");
    assert!(r.says("Grace Hopper") && r.says("2 contacts"));
    r.click_text("Ada Lovelace");
    assert!(r.says("ada@example.org"));
    assert_eq!(r.view.shown.read(|s| s.card.as_ref().map(|c| c.given.clone())), Some("Ada".into()));
}

#[test]
fn new_and_edit_save_through_album_and_a_bad_line_is_named() {
    let mut r = Rig::with(&[]);
    assert!(r.says("No contacts yet"));
    r.act(Action::New);
    assert!(r.says("Save"), "Save shows while editing");
    r.type_in_editor("Given: Ada\nFamily: Lovelace\nFavourite: tea\n");
    r.act(Action::Save);
    assert!(r.says("Line 3: not a field Contacts knows"));
    assert_eq!(r.store.count().unwrap(), 0, "nothing saved");
    r.type_in_editor("Given: Ada\nFamily: Lovelace\nEmail (work): ada@example.org\nBirthday: 1815-12-10\nNote: first\nsecond\n");
    r.act(Action::Save);
    assert_eq!(r.store.count().unwrap(), 1);
    assert_eq!(r.names(), ["Ada Lovelace"]);
    assert!(r.says("ada@example.org") && r.says("1815-12-10"));
    let c = r.view.shown.read(|s| s.card.clone()).unwrap();
    assert_eq!(c.note, "first\nsecond");
    // Edit, then a card nobody would keep: Album says why, nothing changes.
    r.act(Action::Edit);
    r.type_in_editor("Note: nameless\n");
    r.act(Action::Save);
    assert!(r.says("Not saved: not kept: the card has no name"), "Album's check reaches the window");
    r.act(Action::CancelEdit);
    assert_eq!(r.store.get(c.id).unwrap().given, "Ada");
}

#[test]
fn an_edit_from_elsewhere_meanwhile_is_not_overwritten() {
    let mut r = Rig::with(&[("Ada", "Lovelace", "")]);
    r.act(Action::Edit);
    let mut c = r.view.shown.read(|s| s.card.clone()).unwrap();
    c.org = "Changed in the console".into();
    r.store.put(c.clone()).unwrap();
    r.type_in_editor("Given: Augusta\nFamily: Lovelace\n");
    r.act(Action::Save);
    assert!(r.says("it changed meanwhile"));
    assert_eq!(r.store.get(c.id).unwrap().given, "Ada");
}

#[test]
fn search_delete_and_put_back() {
    let mut r = Rig::with(&[("Grace", "Hopper", ""), ("Ada", "Lovelace", ""), ("Alan", "Turing", "")]);
    r.view.search.update(|t| t.set_text("lov"));
    r.frame();
    assert_eq!(r.names(), ["Ada Lovelace"]);
    r.act(Action::Select(r.view.shown.read(|s| s.rows[0].id)));
    r.act(Action::Delete);
    assert_eq!(r.store.count().unwrap(), 2);
    assert!(r.says("Moved to Recently deleted"));
    r.view.search.update(|t| t.set_text(""));
    r.frame();
    assert_eq!(r.names(), ["Grace Hopper", "Alan Turing"]);
    r.act(Action::Tab(1));
    assert_eq!(r.names(), ["Ada Lovelace"]);
    r.act(Action::Select(r.view.shown.read(|s| s.rows[0].id)));
    r.act(Action::Restore);
    assert!(r.says("Ada Lovelace put back"));
    r.act(Action::Tab(0));
    assert_eq!(r.names().len(), 3);
}

#[test]
fn one_accent_action_and_import_export_go_to_the_picker() {
    let mut r = Rig::with(&[("Ada", "Lovelace", "")]);
    r.act(Action::Import { keep_both: false });
    r.act(Action::ExportCard);
    r.act(Action::ExportAll);
    assert_eq!(r.picks, [
        Effect::PickImport { keep_both: false },
        Effect::PickExport { name: "Ada Lovelace.vcf".into(), only: r.view.shown.read(|s| s.card.as_ref().map(|c| c.id)) },
        Effect::PickExport { name: "Contacts.vcf".into(), only: None },
    ]);
    r.run.msg(Msg::Imported { added: 3, alike: 1, refused: 0, first_refusal: String::new(), notes: vec![("photos".into(), 2)] });
    r.frame();
    assert!(r.says("3 added, 1 look like ones you have (left out); left out of the file: photos (2)"));
    // New is the window's one accent action; while editing it gives way to Save.
    let accents = |r: &Rig| r.app.tree().iter().filter(|(_, n)| matches!(n, Node::Text { content, .. } if content == "New" || content == "Save")).count();
    assert_eq!(accents(&r), 1);
    r.act(Action::Edit);
    assert_eq!(accents(&r), 1);
    assert!(r.says("Save") && !r.says("New"));
}

#[test]
fn a_name_from_elsewhere_cannot_reverse_itself_on_screen() {
    let r = Rig::with(&[("evil\u{202E}gnp.exe", "", "")]);
    assert!(r.says("evilgnp.exe"));
    assert!(!r.app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains('\u{202E}'))));
}

#[test]
fn a_late_answer_to_an_older_search_is_dropped() {
    let mut r = Rig::with(&[("Ada", "Lovelace", ""), ("Alan", "Turing", "")]);
    r.view.search.update(|t| t.set_text("a"));
    let first = r.run.tick();
    r.view.search.update(|t| t.set_text("turing"));
    let second = r.run.tick();
    let answer_of = |r: &mut Rig, es: Vec<Effect>| -> Msg {
        let Some(Effect::Album { req, why }) = es.into_iter().next() else { panic!("a search") };
        Msg::Album { why, got: Ok(answer(&mut r.store, req, 0)) }
    };
    let (m1, m2) = (answer_of(&mut r, first), answer_of(&mut r, second));
    r.run.msg(m2);
    r.run.msg(m1);
    r.frame();
    assert_eq!(r.names(), ["Alan Turing"], "the older search's answer came last and was dropped");
    // Cleared while a search is out: its answer doesn't bring the hits back.
    r.view.search.update(|t| t.set_text("ada"));
    let pending = r.run.tick();
    r.view.search.update(|t| t.set_text(""));
    r.run.tick();
    let m = answer_of(&mut r, pending);
    r.run.msg(m);
    r.frame();
    assert_eq!(r.names().len(), 2);
}
