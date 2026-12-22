//! Notes' window headless (notes.md §4): typing saves itself after a
//! pause, switching saves at once, search, pin, delete and put back, the
//! checklist keys, the asks, and a second Notes that only reads.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use atrium_notes::store::{Refused, Store};
use atrium_notes::ui::{Action, Effect, Msg, NotesView, Run, RETRY_FIRST, SAVE_AFTER};
use pergola::node::Node;
use pergola::App;

const T: u64 = 1_766_400_000;

struct Rig {
    _dir: tempfile::TempDir,
    store: Arc<Mutex<Store>>,
    view: NotesView,
    app: App<NotesView>,
    run: Run,
    /// Picker asks, as the binary would get them.
    picks: Vec<Effect>,
    /// When saves are refused, as with a full disk.
    refuse: bool,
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
        let mut r = Rig { _dir: dir, store, view, app, run, picks: Vec::new(), refuse: false };
        r.frame();
        r
    }

    /// Run what the binary's worker would, at once.
    fn effects(&mut self, es: Vec<Effect>) -> usize {
        let mut n = 0;
        for e in es {
            let Effect::Save { id, text, version } = e else {
                self.picks.push(e);
                continue;
            };
            n += 1;
            let got = if self.refuse { Err(Refused::Io("No space left on device".into())) } else { self.store.lock().unwrap().write(&id, &text, T + 100) };
            let more = self.run.msg(Msg::Saved { id, version, got });
            n += self.effects(more);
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

#[test]
fn a_refused_save_waits_before_trying_again() {
    let mut r = Rig::with(&["note"]);
    r.refuse = true;
    r.typing("x");
    let t0 = Instant::now();
    r.tick(t0);
    assert_eq!(r.tick(t0 + SAVE_AFTER), 1);
    assert!(r.says("No space left"));
    // Not every frame: nothing for the next few seconds.
    let tried: usize = (1..200).map(|i| r.tick(t0 + SAVE_AFTER + Duration::from_millis(16 * i))).sum();
    assert_eq!(tried, 0, "a refused save isn't retried every frame");
    // After 5 s, again; refused again, the pause doubles to 10 s.
    let t1 = t0 + SAVE_AFTER + RETRY_FIRST;
    assert_eq!(r.tick(t1), 1);
    assert_eq!(r.tick(t1 + Duration::from_secs(9)), 0);
    assert_eq!(r.tick(t1 + Duration::from_secs(10)), 1);
    // An edit tries again after the usual pause, and it goes through.
    r.typing("y");
    let t2 = t1 + Duration::from_secs(11);
    r.tick(t2);
    r.refuse = false;
    assert_eq!(r.tick(t2 + SAVE_AFTER), 1);
    assert_eq!(r.on_disk(), vec!["xynote"]);
}

#[test]
fn searching_while_typing_stays_quick_over_many_notes() {
    // About 16 MiB of notes, and a short one being typed in.
    let big = "lorem ipsum dolor sit amet ".repeat(31_000);
    let mut notes: Vec<String> = (0..20).map(|i| format!("Big {i}\n{big}")).collect();
    notes.push("Short".into());
    let refs: Vec<&str> = notes.iter().map(String::as_str).collect();
    let mut r = Rig::with(&refs);
    r.view.search.update(|t| t.set_text("short"));
    r.tick(Instant::now());
    assert_eq!(r.titles(), vec!["Short"]);
    let short = r.view.shown.read(|s| s.rows[0].id);
    r.act(Action::Select(short));
    let start = Instant::now();
    for _ in 0..100 {
        r.typing("k");
        r.tick(Instant::now());
    }
    let took = start.elapsed();
    assert_eq!(r.titles(), vec!["kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkShort".to_string()]
        .into_iter().map(|t| t.chars().take(80).collect::<String>()).collect::<Vec<_>>(), "still found as it changes");
    assert!(took < Duration::from_secs(2), "100 edits took {took:?}: the search refolds every note");
}

#[test]
fn import_and_export_through_the_picker() {
    let mut r = Rig::with(&["Trip: Goa/Kerala\nbook"]);
    r.act(Action::Export);
    let Some(Effect::PickExport { name, text, .. }) = r.picks.pop() else { panic!("no export asked") };
    assert_eq!(name, "Trip- Goa-Kerala.md");
    assert_eq!(text, "Trip: Goa/Kerala\nbook");
    r.run.msg(Msg::Exported { name: name.clone(), got: Ok(()) });
    r.frame();
    assert!(r.says("Exported to Trip- Goa-Kerala.md"));
    r.typing("unsaved ");
    r.act(Action::Import);
    assert_eq!(r.picks.pop(), Some(Effect::PickImport));
    let es = r.run.msg(Msg::Imported { name: "list\u{1b}.md".into(), got: Ok("Imported list\n- [ ] a".into()) });
    assert!(r.says("Imported list^[.md"), "the file name's controls are shown, not sent");
    assert_eq!(r.effects(es), 1, "the note being typed is saved before the switch");
    r.frame();
    assert_eq!(r.text(), "Imported list\n- [ ] a");
    assert!(r.on_disk().contains(&"unsaved Trip: Goa/Kerala\nbook".to_string()));
    let es = r.run.msg(Msg::Imported { name: "bad.bin".into(), got: Err("it isn't UTF-8 text".into()) });
    assert!(es.is_empty());
    r.frame();
    assert!(r.says("bad.bin wasn't imported: it isn't UTF-8 text"));
}
