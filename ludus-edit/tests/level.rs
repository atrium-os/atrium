//! A new project's level under the editor, against a real worker in this
//! process. Needs `sh ludus-render/shaders/build.sh`, a Vulkan adapter, and
//! `ludus-cook` named in LUDUS_COOK.

use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fresco_3d::Assets;
use ludus::prelude::*;
use ludus::Index;
use ludus_edit::{Did, Editor, Folder, Taken};
use ludus_level::Level;
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::Renderer;
use ludus_scene::{Input as Heard, Scene};

const SIZE: (u32, u32) = (320, 180);

struct Dir(PathBuf);
impl Dir {
    /// A folder with the template's level cooked in `cooked`.
    fn cooked(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ludus-edit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let cooker = std::env::var_os("LUDUS_COOK").expect("LUDUS_COOK names ludus-cook");
        let cook = Command::new(cooker).arg(source()).arg(dir.join("cooked")).output().unwrap();
        assert!(cook.status.success(), "{}", String::from_utf8_lossy(&cook.stderr));
        Self(dir)
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn source() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/templates/game/level.toml")
}

fn level() -> Level {
    Level::parse(&std::fs::read_to_string(source()).unwrap()).unwrap()
}

fn take(cooked: &Path, own: &Path) -> Result<Taken, String> {
    ludus_edit::take(&Folder::open(cooked, [])?, own)
}

type Colours = Vec<[f32; 4]>;
/// The last picture a worker showed.
#[derive(Clone, Default)]
struct Shown(Arc<Mutex<Colours>>);
impl Shown {
    fn now(&self) -> Colours {
        self.0.lock().unwrap().clone()
    }
}

/// A worker on its own thread for the assets in `assets`.
fn worker(assets: &Path) -> (Scene, Shown) {
    let assets = Assets::new(std::fs::File::open(assets).unwrap().into());
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let shown = Shown::default();
    let last = shown.clone();
    std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders"))).unwrap();
        let mut renderer = Renderer::new(Vulkan::new(SIZE.0, SIZE.1).expect("a Vulkan adapter"), &files.shaders(), 1024).unwrap();
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 24, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, frame| {
            *last.0.lock().unwrap() = frame.colour.clone();
            Ok(())
        })
        .unwrap();
    });
    (Scene::connect(ours).unwrap(), shown)
}

/// Where the editor's view shows a point, in the picture's pixels.
fn seen(editor: &Editor, at: Vec3) -> Vec2 {
    let view = editor.view();
    let p = view.rotation.inverse() * (at - view.origin);
    assert!(p.z < 0.0, "{at} is behind the eye");
    let up = (view.field_of_view / 2.0).tan();
    let (x, y) = (p.x / -p.z / (up * view.aspect), p.y / -p.z / up);
    Vec2::new((x + 1.0) / 2.0 * SIZE.0 as f32, (1.0 - y) / 2.0 * SIZE.1 as f32)
}

fn button(button: u8, at: Vec2, pressed: bool, modifiers: u8) -> Heard {
    Heard::Button { x: at.x, y: at.y, button, pressed, modifiers }
}
fn key(usage: u16) -> Heard {
    Heard::Key { usage, pressed: true, repeat: false, modifiers: 0 }
}
fn differ(a: &Colours, b: &Colours) -> usize {
    assert_eq!((a.len(), b.len()), ((SIZE.0 * SIZE.1) as usize, a.len()));
    a.iter().zip(b).filter(|(a, b)| a != b).count()
}

/// The level's picture in the editor, and the editor.
fn open(dir: &Dir) -> (Editor, Shown) {
    let taken = take(&dir.at("cooked"), &dir.at("own")).unwrap();
    let (scene, shown) = worker(&taken.assets);
    (Editor::open(scene, &taken, &level(), SIZE).unwrap(), shown)
}

#[test]
fn the_editors_picture_of_a_level_is_the_games_and_nothing_in_it_falls() {
    let dir = Dir::cooked("picture");
    let index = Index::decode(&std::fs::read(dir.at("cooked/scene.ludus")).unwrap()).unwrap();
    let (scene, shown) = worker(&dir.at("cooked/assets"));
    let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
    game.settle().unwrap();
    let games = shown.now();
    // The ball hangs over the floor in the level, and in a played game falls.
    for _ in 0..30 {
        game.frame().unwrap();
    }
    game.settle().unwrap();
    assert!(differ(&games, &shown.now()) > 100, "the game plays on");

    let (mut editor, shown) = open(&dir);
    assert_eq!(differ(&games, &shown.now()), 0);
    for _ in 0..30 {
        assert_eq!(editor.act(&[]).unwrap(), []);
        editor.show().unwrap();
    }
    editor.settle().unwrap();
    assert_eq!(differ(&games, &shown.now()), 0);
    editor.quit().unwrap();
}

#[test]
fn a_click_chooses_the_piece_under_it_and_its_marks_leave_no_trace() {
    let dir = Dir::cooked("choose");
    let (mut editor, shown) = open(&dir);
    let plain = shown.now();
    for name in ["crate-a", "crate-c", "ball", "floor"] {
        let at = editor.bounds(name).unwrap();
        // The floor by a corner where nothing stands on it.
        let point = if name == "floor" { Vec3::new(-2.5, 0.0, 2.0) } else { at.centre() };
        let place = seen(&editor, point);
        assert_eq!(editor.act(&[button(1, place, true, 0), button(1, place, false, 0)]).unwrap(), [Did::Chose(Some(name.into()))]);
        assert_eq!(editor.chosen(), Some(name));
        editor.settle().unwrap();
        // The marks glow at the box's corner nearest the eye.
        let eye = editor.view().origin;
        let near = at.corners().into_iter().min_by(|a, b| a.distance(eye).total_cmp(&b.distance(eye))).unwrap();
        if name != "floor" {
            let place = seen(&editor, near);
            let lit = shown.now();
            let glows = (-2..=2).flat_map(|y| (-2..=2).map(move |x| (x, y))).any(|(x, y)| {
                let (x, y) = (place.x as i32 + x, place.y as i32 + y);
                let [r, g, b, _] = lit[(y * SIZE.0 as i32 + x) as usize];
                r > 0.8 && g < 0.6 && b < 0.3
            });
            assert!(glows, "{name}: no mark at {place}");
        }
    }
    // Clicked again it stays chosen; over the sky, nothing is.
    let floor = seen(&editor, Vec3::new(-2.5, 0.0, 2.0));
    assert_eq!(editor.act(&[button(1, floor, true, 0)]).unwrap(), []);
    // A point outside the picture says nothing.
    assert_eq!(editor.act(&[button(1, Vec2::new(-5.0, 3.0), true, 0)]).unwrap(), []);
    assert_eq!(editor.chosen(), Some("floor"));
    assert_eq!(editor.act(&[button(1, Vec2::new(1.0, 1.0), true, 0)]).unwrap(), [Did::Chose(None)]);
    editor.settle().unwrap();
    assert_eq!(differ(&plain, &shown.now()), 0);
    // By name, as the list does it, and let go by Escape.
    editor.choose(Some("crate-b"));
    editor.settle().unwrap();
    let marked = differ(&plain, &shown.now());
    assert!((20..5000).contains(&marked), "{marked} pixels");
    assert_eq!(editor.act(&[key(0x29)]).unwrap(), [Did::Chose(None)]);
    editor.choose(Some("no such piece"));
    editor.settle().unwrap();
    assert_eq!((editor.chosen(), differ(&plain, &shown.now())), (None, 0));
    editor.quit().unwrap();
}

#[test]
fn the_eye_turns_slides_and_comes_nearer_and_home_is_the_levels_own_view() {
    let dir = Dir::cooked("eye");
    let (mut editor, shown) = open(&dir);
    let (plain, home) = (shown.now(), editor.view());
    let middle = Vec2::new(160.0, 90.0);
    let drag = |with: u8, by: Vec2, modifiers: u8| {
        let to = middle + by;
        [button(with, middle, true, modifiers), Heard::Pointer { x: to.x, y: to.y }, button(with, to, false, modifiers), Heard::Pointer { x: 0.0, y: 0.0 }]
    };
    // Turned: as far away, elsewhere, still looking down at the level.
    editor.act(&drag(2, Vec2::new(40.0, 10.0), 0)).unwrap();
    let turned = editor.view();
    assert!(turned.origin.distance(home.origin) > 1.0 && turned.rotation.dot(home.rotation).abs() < 0.99);
    editor.settle().unwrap();
    assert!(differ(&plain, &shown.now()) > 1000);
    // Taken away and given back, as over an opening.
    let eye = editor.seen_from();
    editor.home();
    assert_eq!((editor.seen_from(), editor.view()), (None, home));
    editor.see_from(eye);
    assert_eq!(editor.view(), turned);
    // Slid by Shift and by the middle button alike: moved and not turned.
    let mut ends = Vec::new();
    for (with, shift) in [(2, 0x02), (3, 0)] {
        editor.home();
        editor.act(&drag(with, Vec2::new(40.0, 10.0), shift)).unwrap();
        ends.push(editor.view());
    }
    assert_eq!(ends[0], ends[1]);
    assert!(ends[0].rotation.dot(home.rotation).abs() > 0.99999 && ends[0].origin.distance(home.origin) > 0.5);
    // The wheel, away from the person: nearer.
    let ball = editor.bounds("ball").unwrap().centre();
    editor.act(&[key(0x4a), Heard::Scroll { dx: 0.0, dy: -100.0, phase: 0 }]).unwrap();
    assert!(editor.view().origin.distance(ball) < home.origin.distance(ball) * 0.8);
    // F: the chosen piece in the middle, and large.
    editor.choose(Some("crate-c"));
    editor.act(&[key(0x09)]).unwrap();
    let crate_ = editor.bounds("crate-c").unwrap();
    assert!((seen(&editor, crate_.centre()) - middle).length() < 0.5);
    assert_eq!(editor.act(&[button(1, middle, true, 0)]).unwrap(), []);
    // Home, by its key.
    editor.act(&[key(0x4a), key(0x29)]).unwrap();
    editor.settle().unwrap();
    assert_eq!((editor.view(), differ(&plain, &shown.now())), (home, 0));
    // A place of another shape shows as much from top to bottom.
    editor.shaped(300.0, 300.0);
    editor.shaped(0.0, 300.0);
    assert_eq!(editor.view(), View { aspect: 1.0, ..home });
    editor.quit().unwrap();
}

#[test]
fn a_level_is_taken_whole_once_and_nothing_put_in_its_place_is() {
    let dir = Dir::cooked("take");
    let (cooked, own) = (dir.at("cooked"), dir.at("own"));
    let names = |at: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(at).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    };
    let blobs = names(&cooked.join("assets"));
    assert!(!blobs.is_empty());
    std::fs::create_dir(&own).unwrap();
    std::fs::write(own.join("0".repeat(64)), "of a level before").unwrap();
    // One that a cut-short copy left wrong is copied again.
    std::fs::write(own.join(&blobs[0]), "half").unwrap();
    let taken = take(&cooked, &own).unwrap();
    let had = names(&own);
    assert_eq!(had.len(), blobs.len() + 1, "the level's assets and the marks' cube");
    assert!(blobs.iter().all(|b| had.contains(b)));
    assert_eq!(taken.assets, own);
    // Taken again it needs only the index.
    let away = dir.at("away");
    std::fs::rename(cooked.join("assets"), &away).unwrap();
    std::fs::create_dir(cooked.join("assets")).unwrap();
    take(&cooked, &own).unwrap();

    std::fs::remove_dir_all(&own).unwrap();
    let assets = cooked.join("assets");
    let refused = |put: &dyn Fn(&Path), says: &str| {
        let _ = std::fs::remove_dir_all(&assets);
        std::fs::create_dir(&assets).unwrap();
        for blob in &blobs {
            std::fs::copy(away.join(blob), assets.join(blob)).unwrap();
        }
        let first = assets.join(&blobs[0]);
        std::fs::remove_file(&first).unwrap();
        put(&first);
        let why = take(&cooked, &own).err().expect(says);
        assert!(why.contains(says), "{says}: {why}");
        let _ = std::fs::remove_dir_all(&own);
    };
    refused(&|_| (), "No such file");
    refused(&|at| std::fs::write(at, "something else").unwrap(), "not what its name says");
    refused(&|at| symlink(away.join(&blobs[0]), at).unwrap(), "symbolic link");
    refused(&|at| std::fs::create_dir(at).unwrap(), "not a plain file");
    // A pipe nobody writes to does not hold the editor up.
    refused(&|at| assert!(Command::new("mkfifo").arg(at).status().unwrap().success()), "not a plain file");
    refused(&|at| std::fs::File::create(at).unwrap().set_len((256 << 20) + 1).unwrap(), "too large");
    // Nor is a folder that is a link, however whole what it leads to is.
    std::fs::remove_dir_all(&assets).unwrap();
    symlink(&away, &assets).unwrap();
    assert!(take(&cooked, &own).err().unwrap().contains("assets"));
    assert!(Folder::open(&dir.0, ["cooked", "assets"]).is_err());
    for name in ["", ".", "..", "cooked/assets", "/tmp"] {
        assert!(Folder::open(&dir.0, [name]).err().unwrap().contains("not a name"), "{name}");
    }
}
