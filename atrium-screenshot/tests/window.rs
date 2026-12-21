//! Screenshot's window, headless: pictures as they come off the document
//! channel (a sealed memory file), shown, stepped through, saved and copied.
#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use atrium_screenshot::ui::{Action, Copier, Effect, Msg, Run, ShotView, EMPTY, MAX_COPY};
use atrium_screenshot::{encode_png, take_in, Refused, TILE};
use pergola::event::{Event, Key, KeyEventKind, Modifiers};
use pergola::node::Node;
use pergola::App;

struct Rig {
    view: ShotView,
    app: App<ShotView>,
    run: Run,
    copied: Arc<Mutex<Vec<usize>>>,
    effects: Vec<Effect>,
}

impl Rig {
    fn new() -> Rig {
        let dirty = Arc::new(AtomicBool::new(true));
        let copied = Arc::new(Mutex::new(Vec::new()));
        let c = copied.clone();
        let copier: Copier = Arc::new(move |png: &[u8]| {
            c.lock().unwrap().push(png.len());
            Ok(())
        });
        let view = ShotView::new((960.0, 680.0), dirty.clone(), copier);
        let app = App::new_with_flag(view.clone(), dirty);
        let run = Run::new(view.clone());
        Rig { view, app, run, copied, effects: Vec::new() }
    }

    /// A picture as portcullisd hands it over, through the app's own check.
    fn deliver(&mut self, mime: &str, file: &File) {
        let m = match take_in(mime, file) {
            Ok((w, h, rgba)) => {
                let png = encode_png(w, h, &rgba).unwrap();
                Msg::Taken { name: format!("Screenshot {w}x{h}.png"), width: w, height: h, rgba, png }
            }
            Err(r) => Msg::Refused(r),
        };
        self.run.msg(m);
    }

    fn frame(&mut self) {
        for a in self.view.take_actions() {
            self.effects.extend(self.run.action(a));
        }
        self.run.settle(1.0);
        self.app.tick();
    }

    fn press(&mut self, key: Key, chars: &str, ctrl: bool) {
        let ev = Event::Key { kind: KeyEventKind::Down, key, modifiers: Modifiers { ctrl, ..Modifiers::default() }, chars: chars.into() };
        assert!(self.view.key(&ev), "{key:?} {chars} taken");
        self.frame();
    }

    fn images(&self) -> Vec<(f32, f32, u32, u32)> {
        self.app.tree().iter().filter_map(|(_, n)| match n {
            Node::Image { rect, image } => Some((rect.w().round(), rect.h().round(), image.data().width, image.data().height)),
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

fn memfd(bytes: &[u8], seal: bool) -> File {
    // SAFETY: a NUL-terminated name; memfd_create returns a new descriptor or -1.
    let fd = unsafe { libc::memfd_create(c"shot".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    assert!(fd >= 0);
    // SAFETY: `fd` was just returned and is owned by no one else.
    let mut f = unsafe { File::from_raw_fd(fd) };
    f.write_all(bytes).unwrap();
    if seal {
        // SAFETY: F_ADD_SEALS on our own descriptor.
        let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK) };
        assert_eq!(r, 0);
    }
    f
}

fn bgra(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
    px.repeat((w * h) as usize)
}

fn mime(w: u32, h: u32) -> String {
    format!("image/x-atrium-bgra; width={w}; height={h}")
}

#[test]
fn a_picture_is_shown_fitted_and_its_size_said() {
    let mut r = Rig::new();
    r.frame();
    assert!(r.says(EMPTY), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.deliver(&mime(1920, 1080), &memfd(&bgra(1920, 1080, [200, 100, 50, 0]), true));
    r.frame();
    // A 1920 × 1080 preview in two tiles across, fitted in the 960 × 614
    // viewport less its margins: 928 wide.
    let im = r.images();
    assert_eq!(im.len(), 4, "{im:?}");
    assert!(im.iter().all(|t| t.2 <= TILE && t.3 <= TILE));
    let drawn_w: f32 = im.iter().filter(|t| t.3 == TILE).map(|t| t.0).sum();
    assert_eq!(drawn_w.round(), 928.0, "{im:?}");
    assert!(r.says("1920 × 1080"), "{:?}", r.texts());
    assert!(r.says("as PNG"), "{:?}", r.texts());
    assert!(!r.says(EMPTY));
}

#[test]
fn a_picture_that_could_change_or_lies_about_its_size_is_refused() {
    let mut r = Rig::new();
    r.deliver(&mime(4, 4), &memfd(&bgra(4, 4, [1, 2, 3, 4]), false));
    r.frame();
    assert!(r.says("could have been changed"), "{:?}", r.texts());
    assert!(r.images().is_empty());

    r.deliver(&mime(4, 5), &memfd(&bgra(4, 4, [1, 2, 3, 4]), true));
    r.frame();
    assert!(r.images().is_empty(), "shorter than it says");

    r.deliver("image/png", &memfd(&bgra(4, 4, [1, 2, 3, 4]), true));
    r.frame();
    assert!(r.says(&Refused::Type.words()), "{:?}", r.texts());
    assert!(r.images().is_empty());
}

#[test]
fn copy_and_save_are_the_shown_picture_s_png() {
    let mut r = Rig::new();
    r.deliver(&mime(8, 8), &memfd(&bgra(8, 8, [0, 0, 255, 0]), true));
    r.deliver(&mime(16, 8), &memfd(&bgra(16, 8, [0, 255, 0, 0]), true));
    r.frame();
    assert!(r.says("16 × 8"), "the newest shows: {:?}", r.texts());
    assert!(r.says("2 of 2"), "{:?}", r.texts());

    r.press(Key::Char, "c", true);
    let newest = r.run.shots.current().unwrap().png.clone().unwrap();
    assert_eq!(*r.copied.lock().unwrap(), vec![newest.len()]);
    assert!(r.says("Copied."), "{:?}", r.texts());

    r.press(Key::Left, "", false);
    assert!(r.says("8 × 8") && r.says("1 of 2"), "{:?}", r.texts());
    r.press(Key::Char, "s", true);
    let first = r.run.shots.list[0].id;
    assert!(matches!(r.effects.as_slice(), [Effect::Save { id, .. }] if *id == first), "{:?}", r.effects);
    // The PNG Save writes decodes to the picture, made opaque.
    let png = r.run.png_of(first).unwrap();
    let mut dec = png::Decoder::new(std::io::Cursor::new(png.to_vec())).read_info().unwrap();
    let mut buf = vec![0; dec.output_buffer_size()];
    let info = dec.next_frame(&mut buf).unwrap();
    assert_eq!((info.width, info.height), (8, 8));
    assert_eq!(&buf[..4], &[255, 0, 0, 255]);

    r.run.saved(first, Ok("Screenshot.png".into()));
    r.frame();
    assert!(r.says("Saved as Screenshot.png."), "{:?}", r.texts());
}

#[test]
fn a_png_too_large_for_the_clipboard_is_not_copied() {
    let mut r = Rig::new();
    r.run.msg(Msg::Taken { name: "big".into(), width: 2, height: 2, rgba: vec![0; 16], png: vec![0; MAX_COPY + 1] });
    r.frame();
    assert!(r.says("too large to copy"), "{:?}", r.texts());
    r.press(Key::Char, "c", true);
    assert!(r.copied.lock().unwrap().is_empty());
    assert!(r.says("Not copied"), "{:?}", r.texts());
    assert_eq!(r.view.take_actions(), Vec::<Action>::new());
}
