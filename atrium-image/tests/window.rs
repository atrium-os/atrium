//! Image's window, headless: what it draws as pictures are opened, decoded,
//! zoomed, turned and stepped through, with the decoder's answers given by
//! the test (the decoder itself is tested in atrium-image-decode).

use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use atrium_image::ui::{ImageView, Job, Msg, Run};
use atrium_image::{Action, Pixels};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::node::Node;
use pergola::App;

struct Rig {
    view: ImageView,
    app: App<ImageView>,
    run: Run,
    jobs: mpsc::Receiver<Job>,
    dir: std::path::PathBuf,
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = ImageView::new((1024.0, 720.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let (tx, jobs) = mpsc::channel();
        let run = Run::new(view.clone(), tx);
        let dir = std::env::temp_dir().join(format!("atrium-image-window-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        Rig { view, app, run, jobs, dir }
    }

    fn open(&mut self, name: &str) {
        let p = self.dir.join(name);
        std::fs::write(&p, b"bytes the window never reads").unwrap();
        let file = std::fs::File::open(&p).unwrap();
        self.run.msg(Msg::Opened { name: name.into(), mime: "image/png".into(), file });
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.run.action(a);
        }
        self.run.settle();
        self.app.tick();
    }

    /// Answer every job the decoder was sent with `f(name)`.
    fn answer(&mut self, f: impl Fn(&str) -> Result<Pixels, String>) -> Vec<String> {
        let mut names = Vec::new();
        while let Ok(j) = self.jobs.try_recv() {
            let got = f(&j.name);
            names.push(j.name.clone());
            self.run.msg(Msg::Decoded { index: j.index, name: j.name, got });
        }
        names
    }

    fn images(&self) -> Vec<(f32, f32, u32, u32)> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Image { rect, image } => Some((rect.w(), rect.h(), image.data().width, image.data().height)),
            _ => None,
        }).collect()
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

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn solid(w: u32, h: u32) -> Pixels {
    Pixels::new(w, h, [40, 90, 160, 255].repeat((w * h) as usize)).unwrap()
}

#[test]
fn empty_then_opening_then_fitted() {
    let mut r = Rig::new();
    r.frame();
    assert!(r.says("Open a picture from Files"), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.open("beach.png");
    r.frame();
    assert!(r.says("Opening…"), "{:?}", r.texts());
    assert!(r.says("beach.png"), "the title: {:?}", r.texts());

    assert_eq!(r.answer(|_| Ok(solid(2000, 1000))), vec!["beach.png"]);
    r.frame();
    // The viewport is 1024 × (720 − 38 − 28) = 654: fitting gives 0.512.
    assert_eq!(r.images(), vec![(1024.0, 512.0, 2000, 1000)]);
    assert!(r.says("2000 × 1000 · PNG image"), "{:?}", r.texts());
    assert!(!r.says("Opening…"));
}

#[test]
fn zoom_and_turn() {
    let mut r = Rig::new();
    r.open("a.png");
    r.frame();
    r.answer(|_| Ok(solid(400, 200)));
    r.frame();
    // Smaller than the window: drawn at its own size.
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);

    r.run.action(Action::ZoomIn);
    r.frame();
    assert_eq!(r.images(), vec![(500.0, 250.0, 400, 200)]);
    r.run.action(Action::SetZoom(3.0));
    r.frame();
    assert_eq!(r.images(), vec![(1200.0, 600.0, 400, 200)]);
    r.run.action(Action::ActualSize);
    r.frame();
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);

    r.run.action(Action::TurnRight);
    r.frame();
    assert_eq!(r.images(), vec![(200.0, 400.0, 200, 400)]);
    assert!(r.says("turned 90°"), "{:?}", r.texts());
    r.run.action(Action::TurnLeft);
    r.frame();
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);
}

#[test]
fn keys_reach_the_window() {
    let mut r = Rig::new();
    r.open("a.png");
    r.frame();
    r.answer(|_| Ok(solid(400, 200)));
    r.frame();
    let ctrl = Modifiers { ctrl: true, ..Modifiers::default() };
    assert!(r.view.key(&Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: ctrl, chars: "=".into() }));
    r.frame();
    assert_eq!(r.images()[0].0, 500.0);
    assert!(!r.view.key(&Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: "q".into() }));
}

#[test]
fn several_pictures_and_one_that_fails() {
    let mut r = Rig::new();
    r.open("one.png");
    r.open("two.png");
    r.frame();
    // The shown one is decoded first, then its neighbour.
    let asked = r.answer(|n| if n == "two.png" { Err("not a raster image this decodes".into()) } else { Ok(solid(10, 10)) });
    assert_eq!(asked, vec!["two.png", "one.png"]);
    r.frame();
    assert!(r.says("two.png can't be shown: not a raster image this decodes"), "{:?}", r.texts());
    assert!(r.says("2 of 2"), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.run.action(Action::Previous);
    r.frame();
    assert!(r.says("1 of 2 · 10 × 10"), "{:?}", r.texts());
    assert_eq!(r.images().len(), 1);
    // Already decoded: nothing more is asked of the decoder.
    assert!(r.answer(|_| Ok(solid(1, 1))).is_empty());
}
