//! Image's window, headless: what it draws as pictures are opened, decoded,
//! zoomed, turned and stepped through, with the decoder's answers given by
//! the test (the decoder itself is tested in atrium-image-decode).

use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use atrium_image::ui::{ImageView, Job, Msg, Near, Run};
use atrium_image::{Action, Answer, Pixels, MAX_DECODED_PIXELS, TILE};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::node::Node;
use pergola::App;

struct Rig {
    view: ImageView,
    app: App<ImageView>,
    run: Run,
    jobs: mpsc::Receiver<Job>,
    near: Near,
    dir: std::path::PathBuf,
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = ImageView::new((1024.0, 720.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let (tx, jobs) = mpsc::channel();
        let near = Near::default();
        let run = Run::new(view.clone(), tx, near.clone(), 1.0);
        let dir = std::env::temp_dir().join(format!("atrium-image-window-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        Rig { view, app, run, jobs, near, dir }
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

    /// Answer every job the decoder was sent: `f(box)` gives the picture's
    /// natural size, and the answer is that size fitted into the box.
    fn answer(&mut self, natural: impl Fn(u64) -> Result<(u32, u32), String>) -> Vec<(u64, u32, u32)> {
        let mut asked = Vec::new();
        while let Ok(j) = self.jobs.try_recv() {
            asked.push((j.id, j.max_width, j.max_height));
            let got = natural(j.id).map(|(nw, nh)| {
                let k = (j.max_width as f64 / nw as f64).min(j.max_height as f64 / nh as f64).min(1.0);
                let (w, h) = (((nw as f64 * k) as u32).max(1), ((nh as f64 * k) as u32).max(1));
                Answer { pixels: solid(w, h), natural: (nw, nh) }
            });
            self.run.msg(Msg::Decoded { id: j.id, got });
        }
        asked
    }

    /// The image nodes: drawn size and pixel size, in order.
    fn images(&self) -> Vec<(f32, f32, u32, u32)> {
        let mut v: Vec<_> = self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Image { rect, image } => Some((rect.x(), rect.y(), rect.w(), rect.h(), image.data().width, image.data().height)),
            _ => None,
        }).collect();
        v.sort_by(|a, b| (a.1, a.0).partial_cmp(&(b.1, b.0)).unwrap());
        v.into_iter().map(|(_, _, w, h, pw, ph)| (w, h, pw, ph)).collect()
    }

    /// The drawn picture's whole size: the tiles' extent.
    fn drawn(&self) -> (f32, f32) {
        let rects: Vec<_> = self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Image { rect, .. } => Some(*rect),
            _ => None,
        }).collect();
        let x0 = rects.iter().map(|r| r.x()).fold(f32::MAX, f32::min);
        let y0 = rects.iter().map(|r| r.y()).fold(f32::MAX, f32::min);
        let x1 = rects.iter().map(|r| r.x() + r.w()).fold(f32::MIN, f32::max);
        let y1 = rects.iter().map(|r| r.y() + r.h()).fold(f32::MIN, f32::max);
        ((x1 - x0).round(), (y1 - y0).round())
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
fn empty_then_opening_then_fitted_at_screen_size() {
    let mut r = Rig::new();
    r.frame();
    assert!(r.says("Open a picture from Files"), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.open("beach.png");
    r.frame();
    assert!(r.says("Opening…"), "{:?}", r.texts());
    assert!(r.says("beach.png"), "the title: {:?}", r.texts());

    // The first decode is for the viewport: 1024 × (720 − 38 − 28) = 654,
    // not the file's 4000 × 3000.
    let asked = r.answer(|_| Ok((4000, 3000)));
    assert_eq!(asked.iter().map(|a| (a.1, a.2)).collect::<Vec<_>>(), vec![(1024, 654)]);
    r.frame();
    // Fitted: 654 / 3000 of 4000 wide. Pixels 872 × 654, one tile.
    assert_eq!(r.images(), vec![(872.0, 654.0, 872, 654)]);
    assert!(r.says("4000 × 3000 · PNG image"), "{:?}", r.texts());
    assert!(!r.says("Opening…"));
    // Fitted pixels serve while fitted: nothing more asked.
    r.frame();
    assert!(r.answer(|_| Ok((4000, 3000))).is_empty());
}

#[test]
fn a_12_mp_photo_at_actual_size_is_tiled_and_capped() {
    let mut r = Rig::new();
    r.open("photo.jpg");
    r.frame();
    r.answer(|_| Ok((4000, 3000)));
    r.frame();
    r.run.action(Action::ActualSize);
    r.frame();
    let asked = r.answer(|_| Ok((4000, 3000)));
    let (_, w, h) = asked[0];
    assert!(w as u64 * h as u64 <= MAX_DECODED_PIXELS, "{w}x{h}");
    r.frame();
    let imgs = r.images();
    // Drawn at its own size, in tiles none over TILE a side (4 MiB each).
    assert_eq!(r.drawn(), (4000.0, 3000.0));
    assert!(imgs.len() > 1);
    assert!(imgs.iter().all(|i| i.2 <= TILE && i.3 <= TILE), "{imgs:?}");
}

#[test]
fn zoom_and_turn() {
    let mut r = Rig::new();
    r.open("a.png");
    r.frame();
    r.answer(|_| Ok((400, 200)));
    r.frame();
    // Smaller than the window: drawn at its own size.
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);

    r.run.action(Action::ZoomIn);
    r.frame();
    assert_eq!(r.drawn(), (500.0, 250.0));
    // Already at its own size: not decoded again for a zoom.
    assert!(r.answer(|_| Ok((400, 200))).is_empty());
    r.run.action(Action::SetZoom(3.0));
    r.frame();
    assert_eq!(r.drawn(), (1200.0, 600.0));
    r.run.action(Action::ActualSize);
    r.frame();
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);

    r.run.action(Action::TurnRight);
    r.frame();
    assert_eq!(r.images(), vec![(200.0, 400.0, 200, 400)]);
    assert!(r.says("200 × 400 · PNG image · turned 90°"), "{:?}", r.texts());
    r.run.action(Action::TurnLeft);
    r.frame();
    assert_eq!(r.images(), vec![(400.0, 200.0, 400, 200)]);
}

#[test]
fn keys_reach_the_window() {
    let mut r = Rig::new();
    r.open("a.png");
    r.frame();
    r.answer(|_| Ok((400, 200)));
    r.frame();
    let ctrl = Modifiers { ctrl: true, ..Modifiers::default() };
    assert!(r.view.key(&Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: ctrl, chars: "=".into() }));
    r.frame();
    assert_eq!(r.drawn().0, 500.0);
    assert!(!r.view.key(&Event::Key { kind: KeyEventKind::Down, key: Key::Char, modifiers: Modifiers::default(), chars: "q".into() }));
}

#[test]
fn several_pictures_and_one_that_fails() {
    let mut r = Rig::new();
    r.open("one.png");
    r.open("two.png");
    r.frame();
    // The shown one is asked first, then its neighbour.
    let asked = r.answer(|id| if id == 2 { Err("not a raster image\u{1b}[31m this decodes".into()) } else { Ok((10, 10)) });
    assert_eq!(asked.iter().map(|a| a.0).collect::<Vec<_>>(), vec![2, 1]);
    r.frame();
    assert!(r.says("two.png can't be shown. The decoder says: not a raster image[31m this decodes"), "{:?}", r.texts());
    assert!(r.says("2 of 2"), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.run.action(Action::Previous);
    r.frame();
    assert!(r.says("1 of 2 · 10 × 10"), "{:?}", r.texts());
    assert_eq!(r.images().len(), 1);
    // Already decoded: nothing more is asked of the decoder.
    assert!(r.answer(|_| Ok((1, 1))).is_empty());
}

#[test]
fn going_back_to_a_picture_that_left_the_cache_decodes_it_again() {
    let mut r = Rig::new();
    for i in 0..5 {
        r.open(&format!("{i}.png"));
    }
    r.frame();
    r.answer(|_| Ok((50, 40)));
    r.frame();
    // Shown: the last (4); near: 0 and 3. Walk away to 1, then back.
    r.run.action(Action::Previous);
    r.run.action(Action::Previous);
    r.run.action(Action::Previous);
    r.frame();
    r.answer(|_| Ok((50, 40)));
    for _ in 0..3 {
        r.run.action(Action::Next);
    }
    r.frame();
    assert!(r.says("5 of 5"), "{:?}", r.texts());
    // Picture 4 left the cache and is asked again, by its own id.
    let asked = r.answer(|_| Ok((50, 40)));
    assert!(asked.iter().any(|a| a.0 == 5), "{asked:?}");
    r.frame();
    assert_eq!(r.images(), vec![(50.0, 40.0, 50, 40)]);
    // The decoder thread is told which ids are still wanted.
    assert!(r.near.lock().unwrap().contains(&5));
}

#[test]
fn a_skipped_job_is_sent_again() {
    let mut r = Rig::new();
    r.open("a.png");
    r.frame();
    let j = r.jobs.try_recv().unwrap();
    r.run.msg(Msg::Skipped { id: j.id });
    r.frame();
    assert_eq!(r.answer(|_| Ok((8, 8))).len(), 1);
}
