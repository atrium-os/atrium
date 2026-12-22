//! Notes' window headless (notes.md §4): typing saves itself after a
//! pause, switching saves at once, search, pin, delete and put back, the
//! checklist keys, the asks, and a second Notes that only reads.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_notes::store::{Refused, Store};
use atrium_notes::ui::{Action, Effect, Msg, NotesView, Run, SAVE_AFTER};
use pergola::node::Node;
use pergola::App;

const T: u64 = 1_766_400_000;

struct Rig {
    _dir: tempfile::TempDir,
    store: Arc<Mutex<Store>>,
    view: NotesView,
    app: App<NotesView>,
    run: Run,
}

impl Rig {
    fn with(notes: &[&str]) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = Store::open(dir.path(), T).unwrap();
            for (i, n) in notes.iter().enumerate() {
                s.create(n, T + i as u64).unwrap();
            }
        }
        let store = Arc::new(Mutex::new(Store::open(dir.path(), T).unwrap()));
        Rig::over(dir, store)
    }

    fn over(dir: tempfile::TempDir, store: Arc<Mutex<Store>>) -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = NotesView::new((960.0, 640.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let run = Run::new(view.clone(), store.clone(), false);
        let mut r = Rig { _dir: dir, store, view, app, run };
        r.frame();
        r
    }

    /// Run what the binary's worker would, at once.
    fn effects(&mut self, es: Vec<Effect>) -> usize {
        let n = es.len();
        for e in es {
            let Effect::Save { id, text, version } = e;
            let got = self.store.lock().unwrap().write(&id, &text, T + 100);
            self.run.msg(Msg::Saved { id, version, got });
        }
        n
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            let es = self.run.action(a);
            self.effects(es);
        }
        self.app.tick();
    }

    fn act(&mut self, a: Action) -> usize {
        let es = self.run.action(a);
        let n = self.effects(es);
        self.frame();
        n
    }

    fn tick(&mut self, at: Instant) -> usize {
        let es = self.run.tick(at);
        let n = self.effects(es);
        self.frame();
        n
    }

    fn typing(&self, s: &str) {
        let b = self.view.shown.read(|s| s.buffer.as_ref().map(|b| b.1.clone())).expect("a note open");
        b.update(|b| {
            b.insert(s);
        });
    }

    fn text(&self) -> String {
        self.view.shown.read(|s| s.buffer.as_ref().map(|b| b.1.read(|b| b.to_string()))).unwrap_or_default()
    }

    fn titles(&self) -> Vec<String> {
        self.view.shown.read(|s| s.rows.iter().map(|r| r.title.clone()).collect())
    }

    fn says(&self, words: &str) -> bool {
        self.app.tree().iter().any(|(_, n)| matches!(n, Node::Text { content, .. } if content.contains(words)))
            || self.view.shown.read(|s| s.status.contains(words))
    }

    fn on_disk(&self) -> Vec<String> {
        let s = self.store.lock().unwrap();
        let mut v: Vec<String> = s.list(false).iter().map(|m| s.read(&m.id).unwrap()).collect();
        v.sort();
        v
    }
}

#[test]
fn typing_saves_itself_after_a_pause() {
    let mut r = Rig::with(&[]);
    assert!(r.says("No note chosen"));
    r.act(Action::New);
    r.typing("Groceries\nmilk");
    let t0 = Instant::now();
    assert_eq!(r.tick(t0), 0, "not while typing");
    assert_eq!(r.tick(t0 + SAVE_AFTER / 2), 0);
    assert_eq!(r.tick(t0 + SAVE_AFTER), 1, "saved after the pause");
    assert_eq!(r.on_disk(), vec!["Groceries\nmilk"]);
    assert_eq!(r.tick(t0 + SAVE_AFTER * 3), 0, "nothing new: nothing written");
    assert_eq!(r.titles(), vec!["Groceries"]);
    assert!(r.says("Saved"), "{:?}", r.view.shown.read(|s| s.status.clone()));
}

#[test]
fn switching_notes_saves_at_once_and_search_finds_words_inside() {
    let mut r = Rig::with(&["Trip to Goa\nbook the train", "Recipes\nDal: TOOR, salt"]);
    // The newest is open first.
    assert_eq!(r.text(), "Recipes\nDal: TOOR, salt");
    r.typing("More ");
    let other = r.view.shown.read(|s| s.rows[1].id);
    assert_eq!(r.act(Action::Select(other)), 1, "the change goes before the switch");
    assert!(r.on_disk().contains(&"More Recipes\nDal: TOOR, salt".to_string()));
    assert_eq!(r.text(), "Trip to Goa\nbook the train");
    r.view.search.update(|t| t.set_text("toor"));
    r.tick(Instant::now());
    assert_eq!(r.titles(), vec!["More Recipes"], "case folded, words inside the note");
    r.view.search.update(|t| t.set_text("TRAIN"));
    r.tick(Instant::now());
    assert_eq!(r.titles(), vec!["Trip to Goa"]);
}

#[test]
fn pin_delete_put_back_and_empty() {
    let mut r = Rig::with(&["one", "two", "three"]);
    assert_eq!(r.titles(), vec!["three", "two", "one"]);
    let one = r.view.shown.read(|s| s.rows[2].id);
    r.act(Action::Select(one));
    r.act(Action::Pin);
    assert_eq!(r.titles(), vec!["one", "three", "two"], "pinned first");
    r.act(Action::Delete);
    assert_eq!(r.titles(), vec!["three", "two"]);
    assert!(r.says("Moved to Recently deleted"));
    r.act(Action::Tab(1));
    assert_eq!(r.titles(), vec!["one"]);
    assert!(r.view.shown.read(|s| s.buffer.is_none()), "a deleted note isn't typed in");
    r.act(Action::Restore);
    r.act(Action::Tab(0));
    assert_eq!(r.titles(), vec!["three", "two", "one"], "back, unpinned");
    // Empty Recently deleted asks first.
    let two = r.view.shown.read(|s| s.rows[1].id);
    r.act(Action::Select(two));
    r.act(Action::Delete);
    r.act(Action::EmptyDeleted);
    assert!(r.says("Remove every note in Recently deleted"));
    r.act(Action::Cancel);
    assert_eq!(r.store.lock().unwrap().list(true).len(), 1, "Cancel keeps it");
    r.act(Action::EmptyDeleted);
    r.act(Action::Confirm);
    assert!(r.store.lock().unwrap().list(true).is_empty());
    assert!(r.says("1 removed from Notes"));
}

#[test]
fn checklist_keys() {
    let mut r = Rig::with(&["Packing\ntoothbrush"]);
    let b = r.view.shown.read(|s| s.buffer.as_ref().unwrap().1.clone());
    b.update(|b| {
        let end = b.len_chars();
        b.set_caret(end, false);
    });
    r.act(Action::Checklist);
    assert_eq!(r.text(), "Packing\n- [ ] toothbrush");
    r.act(Action::Tick);
    assert_eq!(r.text(), "Packing\n- [x] toothbrush");
    r.act(Action::Tick);
    assert_eq!(r.text(), "Packing\n- [ ] toothbrush");
    r.act(Action::Checklist);
    assert_eq!(r.text(), "Packing\ntoothbrush");
    // The caret stays at the end of the words.
    assert_eq!(b.read(|b| b.primary().head), b.read(|b| b.len_chars()));
}

#[test]
fn a_failed_save_keeps_the_words_and_says_why() {
    let mut r = Rig::with(&["keep me"]);
    r.typing("x".repeat(atrium_notes::store::MAX_NOTE).as_str());
    let t0 = Instant::now();
    r.tick(t0);
    assert!(r.says("A note can be at most 1 MiB"));
    r.tick(t0 + Duration::from_secs(11));
    assert!(r.says("A note can be at most 1 MiB"));
    assert_eq!(r.on_disk(), vec!["keep me"], "nothing half written");
    assert!(r.text().ends_with("keep me"), "the words are still in the window");
}

#[test]
fn a_second_notes_only_reads() {
    let dir = tempfile::tempdir().unwrap();
    let first = Store::open(dir.path(), T).unwrap();
    drop(first);
    let mut owner = Store::open(dir.path(), T).unwrap();
    owner.create("theirs", T).unwrap();
    let second = Arc::new(Mutex::new(Store::open(dir.path(), T).unwrap()));
    let mut r = Rig::over(dir, second);
    assert!(r.view.shown.read(|s| s.buffer.is_none()), "nothing to type in");
    assert!(r.says("read-only") || r.says(&Refused::ReadOnly.words()));
    r.act(Action::New);
    assert!(r.says(&Refused::ReadOnly.words()));
    drop(owner);
}
