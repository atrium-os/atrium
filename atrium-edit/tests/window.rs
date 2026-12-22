//! Text Editor's window, headless: opening, typing, find and replace,
//! saving, and the asks before changes are lost.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_edit::ui::{Action, Ask, EditView, Effect, Run};
use atrium_edit::{load, LoadError, MAX_DOCS};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::Point;
use pergola::node::Node;
use pergola::text_edit::TextEdit;
use pergola::App;

/// The file a document came from; the window never looks inside it.
type F = u32;

struct Rig {
    run: Run<F>,
    app: App<EditView>,
    effects: Vec<Effect>,
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = EditView::new((900.0, 600.0), dirty.clone());
        let mut app = App::new_with_flag(view.clone(), dirty);
        app.tick();
        Rig { run: Run::new(view), app, effects: Vec::new() }
    }

    fn frame(&mut self) {
        let e = self.run.settle();
        self.effects.extend(e);
        self.app.tick();
        let e = self.run.settle();
        self.effects.extend(e);
        self.app.tick();
    }

    fn open(&mut self, name: &str, bytes: &[u8], file: Option<F>) {
        self.run.opened(name, "text/plain", file, load(bytes));
        self.frame();
    }

    fn key(&mut self, key: Key, chars: &str, modifiers: Modifiers) {
        let ev = Event::Key { kind: KeyEventKind::Down, key, modifiers, chars: chars.into() };
        if !self.run.view.key(&ev) {
            self.app.handle_event(ev);
        }
        self.frame();
    }

    fn typed(&mut self, s: &str) {
        for c in s.chars() {
            self.key(Key::Char, &c.to_string(), Modifiers::default());
        }
    }

    fn act(&mut self, a: Action) {
        let e = self.run.action(a);
        self.effects.extend(e);
        self.frame();
    }

    fn texts(&self) -> Vec<(String, pergola::geom::Rect)> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { rect, content, .. } => Some((content.clone(), *rect)),
            _ => None,
        }).collect()
    }

    fn has(&self, s: &str) -> bool {
        self.texts().iter().any(|(t, _)| t.contains(s))
    }

    fn click(&mut self, label: &str) {
        let r = self.texts().into_iter().filter(|(t, _)| t == label).map(|(_, r)| r).last()
            .unwrap_or_else(|| panic!("no {label:?} on screen: {:?}", self.texts().iter().map(|t| &t.0).collect::<Vec<_>>()));
        let at = Point::new(r.x() + r.w() / 2.0, r.y() + r.h() / 2.0);
        self.app.handle_event(Event::PointerDown { at });
        self.app.handle_event(Event::PointerUp { at });
        self.frame();
    }

    fn text(&self) -> String {
        self.run.docs.current().map(|d| d.text()).unwrap_or_default()
    }

    fn note(&self) -> String {
        self.run.view.shown.get_cloned().note
    }

    fn take(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }
}

fn ctrl() -> Modifiers {
    Modifiers { ctrl: true, ..Modifiers::default() }
}

#[test]
fn opens_a_file_types_and_saves_in_place() {
    let mut r = Rig::new();
    assert!(r.has("start a new document"), "an empty window says what to do");
    r.open("notes.txt", b"hello\r\nworld\r\n", Some(7));
    assert!(r.has("notes.txt"));
    assert!(r.has("CRLF"), "the status bar names the line ending");
    assert!(r.has("2 words"));
    r.typed("Oh, ");
    assert_eq!(r.text(), "Oh, hello\nworld\n");
    assert!(r.has("notes.txt •"), "a changed document has a dot");

    r.key(Key::Char, "s", ctrl());
    let id = r.run.docs.current().unwrap().id;
    assert_eq!(r.take(), vec![Effect::Save { id }]);
    let bytes = r.run.docs.current().unwrap().bytes();
    assert_eq!(bytes, b"Oh, hello\r\nworld\r\n", "written back with its own endings");
    r.run.saved(id, None, None, &bytes, Ok(()));
    r.frame();
    assert!(!r.run.docs.current().unwrap().is_dirty());
    assert!(r.has("Saved notes.txt"));
    assert!(!r.has("notes.txt •"));
}

#[test]
fn a_save_that_raced_an_edit_stays_dirty() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.typed("x");
    let id = r.run.docs.current().unwrap().id;
    let bytes = r.run.docs.current().unwrap().bytes();
    r.typed("y");
    r.run.saved(id, None, None, &bytes, Ok(()));
    r.frame();
    assert!(r.run.docs.current().unwrap().is_dirty(), "the y isn't on disk");
}

#[test]
fn a_new_document_saves_through_the_picker() {
    let mut r = Rig::new();
    r.key(Key::Char, "n", ctrl());
    assert!(r.has("Untitled.txt"), "{:?}", r.texts().iter().map(|t| &t.0).collect::<Vec<_>>());
    r.typed("draft");
    r.key(Key::Char, "s", ctrl());
    let id = r.run.docs.current().unwrap().id;
    assert_eq!(r.take(), vec![Effect::SaveAs { id, name: "Untitled.txt".into() }]);
    r.run.saved(id, Some("draft.md".into()), Some(9), b"draft", Ok(()));
    r.frame();
    let d = r.run.docs.current().unwrap();
    assert_eq!((d.name.as_str(), d.file), ("draft.md", Some(9)));
    assert!(!d.is_dirty());
    r.key(Key::Char, "s", ctrl());
    assert!(r.take().is_empty(), "nothing changed, nothing written");
    assert!(r.note().contains("No changes to save"));
    r.typed("!");
    r.key(Key::Char, "s", ctrl());
    assert_eq!(r.take(), vec![Effect::Save { id }], "now it saves in place");
}

#[test]
fn a_raced_save_from_the_close_ask_keeps_the_document() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.typed("x");
    let id = r.run.docs.current().unwrap().id;
    r.key(Key::Char, "w", ctrl());
    r.click("Save");
    let bytes = r.run.docs.current().unwrap().bytes();
    r.run.docs.current().unwrap().edit(|b| b.insert("y"));
    r.run.saved(id, None, None, &bytes, Ok(()));
    r.frame();
    assert_eq!(r.run.docs.docs.len(), 1, "the y isn't saved: still open");
    assert!(r.run.docs.current().unwrap().is_dirty());
}

#[test]
fn a_file_changed_elsewhere_asks_before_it_is_written_over() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.typed("x");
    let id = r.run.docs.current().unwrap().id;
    r.run.changed_elsewhere(id);
    r.frame();
    assert!(r.has("a.txt was changed elsewhere since it was opened here."));
    r.click("Save Anyway");
    assert_eq!(r.take(), vec![Effect::SaveAnyway { id }]);
    assert_eq!(r.run.view.shown.get_cloned().ask, None);
    r.run.changed_elsewhere(id);
    r.frame();
    r.click("Cancel");
    assert!(r.take().is_empty());
}

#[test]
fn mixed_line_ends_are_said_and_not_rewritten_unasked() {
    let mut r = Rig::new();
    r.open("m.txt", b"a\r\nb\r\nc\n", Some(1));
    assert!(r.has("Mixed line ends, saved as CRLF"));
    r.key(Key::Char, "s", ctrl());
    assert!(r.take().is_empty(), "an unedited file isn't written");
}

#[test]
fn names_lose_bidi_controls() {
    let mut r = Rig::new();
    r.open("evil\u{202E}txt.exe", b"", Some(1));
    assert_eq!(r.run.docs.current().unwrap().name, "eviltxt.exe");
}

#[test]
fn replace_all_counts_the_crlf_it_will_write() {
    // As LF the text is 3000 bytes under 16 MiB, as CRLF 1000 under; doubling
    // 1500 q's fits the first and not the second.
    let body = ("x".repeat(3999) + "\n").repeat(2000) + &"q".repeat(1500);
    let text = body.clone() + &"y".repeat(atrium_edit::MAX_FILE - 3000 - body.len());
    let crlf = text.replace('\n', "\r\n");
    assert_eq!(crlf.len(), atrium_edit::MAX_FILE - 1000);
    for (name, bytes, fits) in [("lf.txt", text.as_bytes(), true), ("crlf.txt", crlf.as_bytes(), false)] {
        let mut r = Rig::new();
        r.open(name, bytes, Some(1));
        assert_eq!(r.run.docs.docs.len(), 1, "{name} opened");
        r.run.view.find.set(TextEdit::new("q"));
        r.run.view.with.set(TextEdit::new("qq"));
        r.act(Action::ReplaceAll);
        if fits {
            assert_eq!(r.note(), "Replaced 1500", "{name}");
        } else {
            assert!(r.note().starts_with("That would make the text larger than 16 MB"), "{name}: {}", r.note());
        }
    }
}

#[test]
fn case_insensitive_find_survives_a_dotted_capital_i() {
    let mut r = Rig::new();
    r.open("t.txt", "Hello from İstanbul".as_bytes(), Some(1));
    r.run.view.find.set(TextEdit::new("hello"));
    r.act(Action::FindNext);
    let sel = r.run.docs.current().unwrap().buffer.get_cloned().primary().range();
    assert_eq!(sel, 0..5);
}

#[test]
fn binary_and_foreign_files_are_refused_with_words() {
    let mut r = Rig::new();
    assert_eq!(load(b"a\0b"), Err(LoadError::Binary));
    r.open("logo.png", b"\x89PNG\r\n\x1a\n\0\0", Some(1));
    assert!(r.run.docs.docs.is_empty());
    assert!(r.note().contains("Couldn't open logo.png"), "{}", r.note());
    r.open("latin1.txt", b"caf\xe9", Some(2));
    assert!(r.run.docs.docs.is_empty());
    assert!(r.note().contains("isn't UTF-8 text (byte 3)"), "{}", r.note());
}

#[test]
fn find_and_replace() {
    let mut r = Rig::new();
    r.open("t.txt", b"Cat cat CAT dog", Some(1));
    r.key(Key::Char, "f", ctrl());
    assert!(r.run.view.find_open.get());
    r.run.view.find.set(TextEdit::new("cat"));
    r.run.view.with.set(TextEdit::new("fox"));
    r.frame();
    r.click("All");
    assert_eq!(r.text(), "fox fox fox dog", "ignoring case by default");
    assert!(r.note().contains("Replaced 3"));
    r.act(Action::Undo);
    assert_eq!(r.text(), "Cat cat CAT dog", "one undo takes back Replace All");

    r.click("Aa");
    assert!(r.run.view.case.get());
    r.act(Action::FindNext);
    r.act(Action::Replace);
    assert_eq!(r.text(), "Cat fox CAT dog", "only the exact match");
    r.run.view.find.set(TextEdit::new("zebra"));
    r.act(Action::FindNext);
    assert!(r.note().contains("No “zebra”"));
    r.key(Key::Escape, "", Modifiers::default());
    assert!(!r.run.view.find_open.get());
}

#[test]
fn find_previous_wraps() {
    let mut r = Rig::new();
    r.open("t.txt", b"ab ab ab", Some(1));
    r.run.view.find.set(TextEdit::new("ab"));
    r.act(Action::FindPrev);
    let sel = r.run.docs.current().unwrap().buffer.get_cloned().primary().range();
    assert_eq!(sel, 6..8, "from the start, the previous match is the last one");
    r.act(Action::FindPrev);
    let sel = r.run.docs.current().unwrap().buffer.get_cloned().primary().range();
    assert_eq!(sel, 3..5);
}

#[test]
fn replace_all_is_bounded() {
    let mut r = Rig::new();
    let big = "a".repeat(200_000);
    r.open("a.txt", big.as_bytes(), Some(1));
    r.run.view.find.set(TextEdit::new("a"));
    r.run.view.with.set(TextEdit::new("b"));
    r.act(Action::ReplaceAll);
    assert!(r.note().contains("More than 100000 matches"), "{}", r.note());
    assert_eq!(r.text(), big, "nothing changed");

    let mut r = Rig::new();
    r.open("a.txt", "a".repeat(20_000).as_bytes(), Some(1));
    r.run.view.find.set(TextEdit::new("a"));
    r.run.view.with.set(TextEdit::new(&"b".repeat(1024)));
    r.act(Action::ReplaceAll);
    assert!(r.note().contains("larger than 16 MB"), "{}", r.note());
    assert_eq!(r.text().len(), 20_000, "nothing changed");
}

#[test]
fn closing_a_changed_document_asks_first() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.typed("x");
    let id = r.run.docs.current().unwrap().id;
    r.key(Key::Char, "w", ctrl());
    assert_eq!(r.run.view.shown.get_cloned().ask, Some(Ask::CloseDoc(id)));
    assert!(r.has("a.txt has changes that aren't saved."));
    r.click("Cancel");
    assert_eq!(r.run.view.shown.get_cloned().ask, None);
    assert_eq!(r.run.docs.docs.len(), 1);

    // Save from the ask: the document closes once the save lands.
    r.key(Key::Char, "w", ctrl());
    r.click("Save");
    assert_eq!(r.take(), vec![Effect::Save { id }]);
    let bytes = r.run.docs.current().unwrap().bytes();
    r.run.saved(id, None, None, &bytes, Ok(()));
    r.frame();
    assert!(r.run.docs.docs.is_empty());

    // Don't Save drops the changes.
    r.open("b.txt", b"two", Some(2));
    r.typed("y");
    r.key(Key::Char, "w", ctrl());
    r.click("Don't Save");
    assert!(r.run.docs.docs.is_empty());
    assert!(r.take().is_empty(), "nothing was written");
}

#[test]
fn a_failed_save_keeps_the_document_and_says_why() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.typed("x");
    let id = r.run.docs.current().unwrap().id;
    r.key(Key::Char, "w", ctrl());
    r.click("Save");
    r.run.saved(id, None, None, b"xone", Err("disk full".into()));
    r.frame();
    assert_eq!(r.run.docs.docs.len(), 1);
    assert!(r.run.docs.current().unwrap().is_dirty());
    assert!(r.note().contains("Couldn't save a.txt: disk full"));
}

#[test]
fn closing_the_window_with_changes_asks_once() {
    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.act(Action::CloseWindow);
    assert_eq!(r.take(), vec![Effect::Quit], "nothing to lose");

    let mut r = Rig::new();
    r.open("a.txt", b"one", Some(1));
    r.open("b.txt", b"two", Some(2));
    r.typed("x");
    r.act(Action::CloseWindow);
    assert!(r.take().is_empty());
    assert!(r.has("A document has changes that aren't saved."));
    r.act(Action::CloseWindow);
    assert_eq!(r.take(), vec![Effect::Quit], "asked twice: quit");
}

#[test]
fn tabs_and_the_document_limit() {
    let mut r = Rig::new();
    r.open("a.txt", b"A", Some(1));
    r.open("b.md", b"# B", Some(2));
    assert!(r.has("Markdown"));
    r.click("a.txt");
    assert_eq!(r.text(), "A");
    assert!(r.has("Plain text"));
    r.key(Key::Tab, "", ctrl());
    assert_eq!(r.text(), "# B");
    for i in 2..MAX_DOCS {
        r.open(&format!("{i}.txt"), b"", Some(i as u32));
    }
    assert_eq!(r.run.docs.docs.len(), MAX_DOCS);
    r.open("one-too-many.txt", b"", Some(99));
    assert_eq!(r.run.docs.docs.len(), MAX_DOCS);
    assert!(r.note().contains("16 documents are open already"), "{}", r.note());
}

#[test]
fn open_asks_for_the_picker() {
    let mut r = Rig::new();
    r.key(Key::Char, "o", ctrl());
    assert_eq!(r.take(), vec![Effect::PickOpen]);
}

#[test]
fn a_frame_doesnt_copy_a_large_document() {
    // 100,000 replacements leave a large undo history; each frame reads
    // every document's dirty flag, which must not clone it.
    let mut r = Rig::new();
    r.open("big.txt", "ab ".repeat(100_000).as_bytes(), Some(1));
    r.open("big2.txt", "ab ".repeat(100_000).as_bytes(), Some(2));
    for _ in 0..2 {
        r.run.view.find.set(TextEdit::new("a"));
        r.run.view.with.set(TextEdit::new("c"));
        r.act(Action::ReplaceAll);
        r.act(Action::Step(true));
    }
    let t = std::time::Instant::now();
    for _ in 0..200 {
        r.run.settle();
    }
    assert!(t.elapsed() < std::time::Duration::from_millis(200), "{:?}", t.elapsed());
}
