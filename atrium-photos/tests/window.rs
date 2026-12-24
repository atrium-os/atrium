//! Photos' window, headless: the walk, thumbnails asked of the decoder one
//! at a time and kept on disk, months, grey tiles, the viewer, and the asks
//! of Files and Image. The decoder's answers are the test's.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use atrium_image::Pixels;
use atrium_photos::library::{walk, Facts};
use atrium_photos::thumb::Thumb;
use atrium_photos::ui::{layout, month_label, rows_between, thumb_answer, Action, Job, Msg, Out, PhotosView, Row, Run};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::geom::Point;
use pergola::node::Node;
use pergola::App;

struct Rig {
    view: PhotosView,
    app: App<PhotosView>,
    run: Run,
    jobs: mpsc::Receiver<Job>,
    _t: tempfile::TempDir,
    pics: PathBuf,
    data: PathBuf,
}

fn open_dir(p: &Path) -> OwnedFd {
    rustix::fs::open(p, rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY, rustix::fs::Mode::empty()).unwrap()
}

impl Rig {
    fn new(files: &[&str]) -> Rig {
        let t = tempfile::tempdir().unwrap();
        let (pics, data) = (t.path().join("Pictures"), t.path().join("data"));
        std::fs::create_dir_all(&data).unwrap();
        for f in files {
            let p = pics.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, f.as_bytes()).unwrap();
        }
        Rig::on(t, pics, data)
    }

    fn on(t: tempfile::TempDir, pics: PathBuf, data: PathBuf) -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let view = PhotosView::new((1120.0, 760.0), dirty.clone());
        let app = App::new_with_flag(view.clone(), dirty);
        let (tx, jobs) = mpsc::channel();
        let root = pics.exists().then(|| open_dir(&pics));
        let run = Run::new(view.clone(), tx, 1.0, root, Some(data.clone()));
        Rig { view, app, run, jobs, _t: t, pics, data }
    }

    /// The same folders, a fresh window (as after a restart).
    fn again(self) -> Rig {
        let Rig { _t, pics, data, .. } = self;
        Rig::on(_t, pics, data)
    }

    fn walk(&mut self) {
        let w = walk(&open_dir(&self.pics));
        self.run.msg(Msg::Walked(w));
        self.frame();
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.run.action(a);
        }
        self.run.settle();
        self.app.tick();
    }

    /// Answer the thumbnail jobs, one at a time as they are asked: `f`
    /// gives a picture's date taken, or `Err` for a refusal.
    fn thumbs(&mut self, f: impl Fn(&str) -> Result<Option<&'static str>, &'static str>) -> Vec<String> {
        let mut asked = Vec::new();
        loop {
            let mut got = false;
            while let Ok(j) = self.jobs.try_recv() {
                let Job::Thumb { path, .. } = j else { panic!("a full-size job while making thumbnails") };
                assert!(self.jobs.try_recv().is_err(), "one thumbnail job at a time");
                let answer = match f(&path) {
                    Ok(taken) => thumb_answer(4, 2, [90, 120, 200, 255].repeat(8), (4000, 2000), taken.map(String::from), true, 1),
                    Err(why) => (Facts { refused: Some(why.into()), ..Facts::default() }, None),
                };
                asked.push(path.clone());
                self.run.msg(Msg::Thumbed { path, got: Ok(answer) });
                got = true;
            }
            self.frame();
            if !got {
                return asked;
            }
        }
    }

    fn texts(&self) -> Vec<String> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Text { content, .. } => Some(content.clone()),
            _ => None,
        }).collect()
    }

    fn says(&self, w: &str) -> bool {
        self.texts().iter().any(|t| t.contains(w))
    }

    fn images(&self) -> usize {
        self.app.tree().iter().filter(|(_, n)| matches!(n, Node::Image { .. })).count()
    }

    fn click(&mut self, x: f32, y: f32) {
        let at = Point::new(x, y);
        self.app.handle_event(Event::PointerDown { at });
        self.app.handle_event(Event::PointerUp { at });
        self.frame();
    }

    fn key(&mut self, key: Key) {
        let ev = Event::Key { kind: KeyEventKind::Down, key, modifiers: Modifiers::default(), chars: String::new() };
        assert!(self.view.key(&ev));
        self.frame();
    }
}

#[test]
fn months_lay_out_in_rows_and_only_rows_near_the_view_are_drawn() {
    let (rows, h, cols) = layout(&[("July 2024".into(), 13), ("June 2024".into(), 1)], 1120.0);
    assert_eq!(cols, 6);
    let tiles: Vec<(usize, usize)> = rows.iter().filter_map(|r| match r { Row::Tiles { first, count, .. } => Some((*first, *count)), _ => None }).collect();
    assert_eq!(tiles, [(0, 6), (6, 6), (12, 1), (13, 1)]);
    assert_eq!(rows.iter().filter(|r| matches!(r, Row::Month { .. })).count(), 2);
    assert!(h > rows.last().unwrap().y());
    assert_eq!(rows_between(&rows, 0.0, 20.0), 0..1);
    assert_eq!(rows_between(&rows, 0.0, 60.0), 0..2);
    assert_eq!(rows_between(&rows, h, h + 100.0).len(), 0);
    assert_eq!(layout(&[("x".into(), 3)], 10.0).2, 1, "always one column");
    assert_eq!(month_label("2024:07:14 10:02:00"), "July 2024");
    assert_eq!(month_label("2024:13:01 00:00:00"), "Undated");
}

#[test]
fn the_walk_then_thumbnails_one_at_a_time_then_months_by_date_taken() {
    let mut r = Rig::new(&["a.jpg", "b.png", "2024/July/c.jpg"]);
    r.frame();
    assert!(r.says("Looking in Pictures"));
    r.walk();
    assert!(r.says("3 pictures"));
    assert!(r.says("making thumbnails"));
    let asked = r.thumbs(|p| Ok(match p { "a.jpg" => Some("2024:07:14 10:02:00"), "b.png" => Some("2023:01:02 03:04:05"), _ => Some("2024:07:01 08:00:00") }));
    assert_eq!(asked.len(), 3, "each picture once: {asked:?}");
    assert!(r.says("July 2024") && r.says("January 2023"), "{:?}", r.texts());
    assert!(!r.says("making thumbnails"));
    assert_eq!(r.images(), 3);
    // Newest first: a (14 July), c (1 July), b (2023).
    assert_eq!(r.run.order, ["a.jpg", "2024/July/c.jpg", "b.png"]);
    // Written to Photos' data: the index and one raw thumbnail each.
    let thumbs: Vec<_> = std::fs::read_dir(r.data.join("thumbs")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(thumbs.len(), 3);
    assert!(thumbs.iter().all(|n| n.ends_with(".thumb")), "{thumbs:?}");
    assert!(r.data.join("index").exists());
    let b = std::fs::read(r.data.join("thumbs").join(&thumbs[0])).unwrap();
    assert!(Thumb::decode(&b).is_some());

    // After a restart nothing is decoded again: the thumbnails come from disk.
    let mut r = r.again();
    r.walk();
    assert!(r.jobs.try_recv().is_err(), "no picture decoded again");
    assert_eq!(r.images(), 3);
    assert!(r.says("July 2024"));
}

#[test]
fn a_picture_the_decoder_refuses_is_a_grey_tile_with_its_name_and_words() {
    let mut r = Rig::new(&["good.jpg", "bad\u{202e}gpj.exe.jpg"]);
    r.walk();
    r.thumbs(|p| if p.starts_with("bad") { Err("not a picture it knows") } else { Ok(None) });
    assert_eq!(r.images(), 1);
    assert!(r.says("not a picture it knows"));
    assert!(r.says("badgpj.exe.jpg"), "the bidi control is gone: {:?}", r.texts());
    assert!(!r.texts().iter().any(|t| t.contains('\u{202e}')));
    // A refused picture isn't asked again on the next walk.
    r.walk();
    assert!(r.jobs.try_recv().is_err());
}

#[test]
fn a_refusal_from_a_broken_session_is_asked_again_at_the_next_start_only() {
    let mut r = Rig::new(&["slow.jpg", "bad.jpg"]);
    r.walk();
    let Ok(Job::Thumb { path, .. }) = r.jobs.try_recv() else { panic!() };
    let retry = path == "slow.jpg";
    r.run.msg(Msg::Thumbed { path, got: Ok((Facts { refused: Some("timed out".into()), retry, ..Facts::default() }, None)) });
    r.frame();
    let Ok(Job::Thumb { path, .. }) = r.jobs.try_recv() else { panic!() };
    r.run.msg(Msg::Thumbed { path, got: Ok((Facts { refused: Some("not a picture".into()), retry: !retry, ..Facts::default() }, None)) });
    r.frame();
    assert!(r.jobs.try_recv().is_err(), "neither asked again in this run");
    r.run.save();
    let mut r = r.again();
    r.walk();
    assert_eq!(r.thumbs(|_| Ok(None)), ["slow.jpg"], "only the one a broken session refused");
}

#[test]
fn a_changed_file_is_decoded_again_and_keeps_one_thumbnail() {
    let mut r = Rig::new(&["a.jpg"]);
    r.walk();
    r.thumbs(|_| Ok(None));
    std::fs::remove_file(r.pics.join("a.jpg")).unwrap();
    std::fs::write(r.pics.join("a.jpg"), b"another picture, longer").unwrap();
    r.walk();
    assert_eq!(r.thumbs(|_| Ok(None)), ["a.jpg"]);
    let after: Vec<_> = std::fs::read_dir(r.data.join("thumbs")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(after.len(), 1);
}

#[test]
fn the_viewer_opens_on_a_press_and_steps_with_the_keys() {
    let mut r = Rig::new(&["a.jpg", "b.jpg"]);
    r.walk();
    r.thumbs(|p| Ok(Some(if p == "a.jpg" { "2024:07:14 10:02:00" } else { "2024:07:13 10:02:00" })));
    // The first tile: below the header, the month's heading and the padding.
    let y = atrium_chrome::HEADER_BAR_H + 16.0 + 40.0 + 80.0;
    r.click(16.0 + 80.0, y);
    assert_eq!(r.run.viewing, Some(0));
    let Ok(Job::Full { path, max_width, max_height, .. }) = r.jobs.try_recv() else { panic!("the full picture is asked for") };
    assert_eq!(path, "a.jpg");
    assert!(max_width <= 1120 && max_height <= 760);
    assert!(r.says("Opening"));
    assert!(r.says("1 of 2 · taken 14 July 2024, 10:02"), "{:?}", r.texts());
    let px = Pixels::new(400, 200, [10, 20, 30, 255].repeat(400 * 200)).unwrap();
    r.run.msg(Msg::Full { path, got: Ok((px, (4000, 2000))) });
    r.frame();
    assert_eq!(r.images(), 1, "the picture only, the timeline is gone");
    assert!(!r.says("Opening"));
    r.key(Key::Right);
    assert_eq!(r.run.viewing, Some(1));
    assert!(matches!(r.jobs.try_recv(), Ok(Job::Full { path, .. }) if path == "b.jpg"));
    r.run.msg(Msg::Full { path: "b.jpg".into(), got: Err("cut short".into()) });
    r.frame();
    assert!(r.says("b.jpg can't be shown. The decoder says: cut short"));
    r.key(Key::Right);
    assert_eq!(r.run.viewing, Some(1), "no picture after the last");
    r.key(Key::Escape);
    assert_eq!(r.run.viewing, None);
    assert_eq!(r.images(), 2);
}

#[test]
fn files_is_asked_to_show_a_picture_with_the_press() {
    let mut r = Rig::new(&["a.jpg", "2024/July/b.jpg"]);
    r.walk();
    r.thumbs(|p| Ok(Some(if p == "a.jpg" { "2024:07:14 10:02:00" } else { "2024:07:13 10:02:00" })));
    r.run.action(Action::Open(0));
    r.run.action(Action::ShowInFiles(None));
    assert!(r.run.outbox.is_empty(), "no press, no ask");
    r.run.action(Action::ShowInFiles(Some([4; 16])));
    r.run.action(Action::Next);
    r.run.action(Action::ShowInFiles(Some([6; 16])));
    assert_eq!(r.run.outbox, [
        Out::ShowInFiles { at: vec![], name: "a.jpg".into(), press: [4; 16] },
        Out::ShowInFiles { at: vec!["2024".into(), "July".into()], name: "b.jpg".into(), press: [6; 16] },
    ]);
    // Open checks the file against the walk: a file put in its place is refused.
    std::fs::remove_file(r.pics.join("2024/July/b.jpg")).unwrap();
    std::fs::write(r.pics.join("2024/July/b.jpg"), b"another file in its place").unwrap();
    assert!(r.run.open("2024/July/b.jpg").is_err());
    assert!(r.run.open("../data/index").is_err());
}

#[test]
fn delete_asks_files_once_and_only_its_yes_forgets_the_picture() {
    let mut r = Rig::new(&["a.jpg", "b.jpg", "c.jpg"]);
    r.walk();
    r.thumbs(|p| Ok(Some(match p { "a.jpg" => "2024:07:14 10:02:00", "b.jpg" => "2024:07:13 10:02:00", _ => "2024:07:12 10:02:00" })));
    r.run.action(Action::Delete);
    assert!(r.run.outbox.is_empty(), "nothing open, nothing to delete");
    r.run.action(Action::Open(1));
    r.frame();
    r.key(Key::Delete);
    r.run.action(Action::Delete);
    assert_eq!(r.run.outbox, [Out::Remove { path: "b.jpg".into() }], "one ask at a time");
    r.run.outbox.clear();
    r.frame();
    let slot = |r: &Rig| r.app.tree().iter().any(|(_, n)| matches!(n, Node::Rect { rect, .. } if rect.w() == 1120.0 && rect.h() == 760.0));
    assert!(slot(&r), "Files' sheet has the window while it asks");
    // The person says no: everything stays.
    r.run.removed("b.jpg", Ok(false));
    r.frame();
    assert!(!slot(&r));
    assert_eq!(r.run.order.len(), 3);
    // Files refuses: its words, nothing forgotten.
    r.run.action(Action::Delete);
    r.run.removed("b.jpg", Err("“b.jpg” in Pictures changed since you were asked; nothing was deleted".into()));
    r.frame();
    assert!(r.says("Not deleted: “b.jpg” in Pictures changed"));
    assert_eq!(r.run.order.len(), 3);
    // Yes (Files deleted it): its record and thumbnail go, the next picture shows.
    let thumbs = || std::fs::read_dir(r.data.join("thumbs")).unwrap().count();
    assert_eq!(thumbs(), 3);
    r.run.outbox.clear();
    r.run.action(Action::Delete);
    std::fs::remove_file(r.pics.join("b.jpg")).unwrap();
    r.run.removed("b.jpg", Ok(true));
    r.frame();
    assert_eq!(r.run.order, ["a.jpg", "c.jpg"]);
    assert_eq!(r.run.viewing, Some(1));
    assert!(r.says("Deleted “b.jpg”"));
    assert_eq!(std::fs::read_dir(r.data.join("thumbs")).unwrap().count(), 2);
    assert!(!std::fs::read_to_string(r.data.join("index")).unwrap().contains("b.jpg"));
}

#[test]
fn without_the_pictures_folder_it_says_how_to_allow_it() {
    let t = tempfile::tempdir().unwrap();
    let (pics, data) = (t.path().join("none"), t.path().join("data"));
    let mut r = Rig::on(t, pics, data);
    r.frame();
    assert!(r.says("Photos may not look at your Pictures folder"));
    assert!(r.jobs.try_recv().is_err());
}

#[test]
fn with_no_decoder_nothing_is_recorded_and_a_rescan_tries_again() {
    let mut r = Rig::new(&["a.jpg"]);
    r.walk();
    let Ok(Job::Thumb { path, .. }) = r.jobs.try_recv() else { panic!() };
    r.run.msg(Msg::Thumbed { path, got: Err("no worker".into()) });
    r.frame();
    assert!(r.says("the image decoder isn't there"));
    assert!(r.jobs.try_recv().is_err(), "not asked again and again");
    assert!(r.run.index.records.is_empty());
    r.run.action(Action::Rescan);
    assert_eq!(r.run.outbox, [Out::Walk]);
    r.walk();
    assert!(matches!(r.jobs.try_recv(), Ok(Job::Thumb { .. })));
}

#[test]
fn a_turned_photo_is_upright_and_its_size_is_the_turned_one() {
    // 2 × 1 pixels, orientation 6 (a quarter clockwise).
    let (f, t) = thumb_answer(2, 1, [1, 0, 0, 255, 2, 0, 0, 255].to_vec(), (4000, 2000), None, false, 6);
    let t = t.unwrap();
    assert_eq!((t.width, t.height), (1, 2));
    assert_eq!((f.width, f.height), (2000, 4000));
    assert_eq!(&t.rgba[..4], &[1, 0, 0, 255]);
    let (f, t) = thumb_answer(2, 2, vec![0; 3], (2, 2), None, false, 1);
    assert!(t.is_none() && f.refused.is_some(), "an answer that doesn't add up is a refusal");
}
