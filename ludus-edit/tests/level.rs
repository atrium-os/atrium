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
use ludus_edit::{Bounds, Did, Editor, Folder, Taken, Tool, Which};
use ludus_level::{edited, place, Level, Placing};
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::Renderer;
use ludus_scene::{Input as Heard, Scene};

const SIZE: (u32, u32) = (320, 180);

struct Dir(PathBuf);
impl Dir {
    /// A folder with the template's level cooked in `cooked`.
    fn cooked(tag: &str) -> Self {
        Self::cooked_of(tag, &source())
    }
    /// A folder with the level `text`, whose art is the template's, beside
    /// it and cooked.
    fn cooked_text(tag: &str, text: &str) -> Self {
        Self::cooked_beside(tag, text, &source())
    }
    /// The same with the art that lies beside the level `like`.
    fn cooked_beside(tag: &str, text: &str, like: &Path) -> Self {
        let beside = std::env::temp_dir().join(format!("ludus-edit-{tag}-text-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&beside);
        std::fs::create_dir(&beside).unwrap();
        symlink(like.with_file_name("art"), beside.join("art")).unwrap();
        std::fs::write(beside.join("level.toml"), text).unwrap();
        let dir = Self::cooked_of(tag, &beside.join("level.toml"));
        std::fs::remove_dir_all(&beside).unwrap();
        dir
    }
    fn cooked_of(tag: &str, level: &Path) -> Self {
        let dir = std::env::temp_dir().join(format!("ludus-edit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let cooker = std::env::var_os("LUDUS_COOK").expect("LUDUS_COOK names ludus-cook");
        let cook = Command::new(cooker).arg(level).arg(dir.join("cooked")).output().unwrap();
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

/// How many pixels are apart by more than an eye could tell. Two ways to
/// the same place are not the same to the last bit.
fn apart(a: &Colours, b: &Colours) -> usize {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| (a - b).abs() > 0.004)).count()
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
        assert_eq!(editor.act(&[button(1, place, true, 0), button(1, place, false, 0)]).unwrap(), [Did::Chose(vec![name.into()])]);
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
    assert_eq!(editor.act(&[button(1, floor, true, 0), button(1, floor, false, 0)]).unwrap(), []);
    // A point outside the picture says nothing.
    assert_eq!(editor.act(&[button(1, Vec2::new(-5.0, 3.0), true, 0)]).unwrap(), []);
    assert_eq!(editor.chosen(), Some("floor"));
    assert_eq!(editor.act(&[button(1, Vec2::new(1.0, 1.0), true, 0)]).unwrap(), [Did::Chose(vec![])]);
    editor.settle().unwrap();
    assert_eq!(differ(&plain, &shown.now()), 0);
    // By name, as the list does it, and let go by Escape.
    editor.choose(Some("crate-b")).unwrap();
    editor.settle().unwrap();
    let marked = differ(&plain, &shown.now());
    assert!((20..5000).contains(&marked), "{marked} pixels");
    assert_eq!(editor.act(&[key(0x29)]).unwrap(), [Did::Chose(vec![])]);
    editor.choose(Some("no such piece")).unwrap();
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
    editor.choose(Some("crate-c")).unwrap();
    editor.act(&[key(0x09)]).unwrap();
    let crate_ = editor.bounds("crate-c").unwrap();
    assert!((seen(&editor, crate_.centre()) - middle).length() < 0.5);
    assert_eq!(editor.act(&[button(1, middle, true, 0), button(1, middle, false, 0)]).unwrap(), []);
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
    assert_eq!(had.len(), blobs.len() + 3, "the level's assets and the editor's three shapes");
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

/// The template with a lamp and a tipped crate of three different sizes.
fn furnished() -> String {
    let text = std::fs::read_to_string(source()).unwrap();
    let text = text.replace("[values]", "[[light]]\nname = \"lamp\"\nat = [-1, 1.5, 2]\npower = [60, 50, 40]\nrange = 6\n\n[values]");
    let tipped = "turn = [0, 35, 0]\nscale = 0.75";
    assert!(text.contains(tipped));
    text.replace(tipped, "turn = [10, 35, 0]\nscale = [0.75, 1, 0.5]")
}

#[test]
fn a_thing_dragged_is_drawn_where_its_level_cooked_again_has_it_and_undone_is_as_it_was() {
    let text = furnished();
    let dir = Dir::cooked_text("drag", &text);
    let level = Level::parse(&text).unwrap();
    let open = |dir: &Dir, level: &Level| {
        let taken = take(&dir.at("cooked"), &dir.at("own")).unwrap();
        let (scene, shown) = worker(&taken.assets);
        (Editor::open(scene, &taken, level, SIZE).unwrap(), shown)
    };
    let (mut editor, shown) = open(&dir, &level);
    let plain = shown.now();
    let y = Vec3::Y;
    // What, the key of the tool, and a drag from one place to another, each
    // from where the thing stands.
    let crate_c = level.placing("crate-c").unwrap();
    let own_y = Quat::from_euler(ludus::bevy_math::EulerRot::YXZ, 35f32.to_radians(), 10f32.to_radians(), 0.0) * y;
    let moved = Placing { at: [-3.0, 1.0, -2.0], ..crate_c };
    let lamp = level.placing("lamp").unwrap();
    let ball = level.placing("ball").unwrap();
    let every = Vec3::ONE.normalize();
    for (name, key_of, tool, from, to, want) in [
        ("crate-c", 0x1a, Tool::Move, y * 1.0, y * 1.6, Some(moved)),
        ("crate-c", 0x15, Tool::Size, own_y * 0.9, own_y * 1.35, Some(Placing { scale: [0.75, 1.5, 0.5], ..crate_c })),
        ("crate-c", 0x08, Tool::Turn, Vec3::ZERO, Vec3::ZERO, None),
        ("lamp", 0x15, Tool::Size, y * 0.5, y * 1.0, Some(Placing { at: [-1.0, 2.0, 2.0], ..lamp })),
        // A ball has the one handle that keeps it round.
        ("ball", 0x15, Tool::Size, every * 1.2, every * 1.8, Some(Placing { scale: [1.5; 3], ..ball })),
    ] {
        editor.choose(Some(name)).unwrap();
        let took = editor.act(&[key(key_of)]).unwrap();
        assert!(took.is_empty() || took == [Did::Took(tool)], "{took:?}");
        assert_eq!(editor.tool(), tool);
        let at = Vec3::from(level.placing(name).unwrap().at);
        let (from, to) = match want {
            Some(_) => (seen(&editor, at + from), seen(&editor, at + to)),
            None => {
                // On the ring about y, whose radius the box says.
                let b = editor.bounds(name).unwrap();
                let out = b.corners().into_iter().map(|c| c.distance(at)).fold(0.0, f32::max) * 1.1;
                let radius = out.max(editor.view().origin.distance(at) * 0.13);
                let on = |d: f32| at + Vec3::new(d.to_radians().sin(), 0.0, d.to_radians().cos()) * radius;
                (seen(&editor, on(10.0)), seen(&editor, on(43.0)))
            }
        };
        // Given back by Escape, it was never dragged.
        let held = [button(1, from, true, 0), Heard::Pointer { x: to.x, y: to.y }];
        assert_eq!(editor.act(&held).unwrap(), [], "{name}");
        assert_ne!(editor.placing(name), level.placing(name), "{name} did not follow the pointer");
        assert_eq!(editor.act(&[key(0x29), button(1, to, false, 0)]).unwrap(), [], "{name}");
        assert_eq!(editor.placing(name), level.placing(name));

        editor.act(&held).unwrap();
        let did = editor.act(&[button(1, to, false, 0)]).unwrap();
        let [Did::Placed(all)] = did.as_slice() else { panic!("{name}: {did:?}") };
        let [(who, placed)] = all.as_slice() else { panic!("{name}: {all:?}") };
        assert_eq!(who, name);
        if let Some(want) = want {
            assert_eq!(*placed, want, "{name}");
        } else {
            assert_ne!(placed.turn, crate_c.turn);
        }
        editor.choose(None).unwrap();
        editor.settle().unwrap();
        let dragged = shown.now();
        assert!(differ(&plain, &dragged) > 20, "{name} looks as it did");

        let new = edited(&text, &place(&text, name, placed).unwrap()).unwrap();
        let again = Dir::cooked_text("again", &new);
        let (other, cooked) = open(&again, &Level::parse(&new).unwrap());
        let off = apart(&dragged, &cooked.now());
        assert!(off <= 12, "{name}: {off} pixels are not the cooked level's");
        other.quit().unwrap();

        editor.arrange(&level).unwrap();
        editor.settle().unwrap();
        assert_eq!(differ(&plain, &shown.now()), 0, "{name} is not back where it was");
    }
    // The tipped crate sized along one of its own axes is no sheared one;
    // a click on a handle that goes nowhere places nothing and keeps the
    // choice.
    editor.choose(Some("crate-c")).unwrap();
    editor.take_tool(Tool::Move).unwrap();
    let on = seen(&editor, Vec3::from(crate_c.at) + y);
    assert_eq!(editor.act(&[button(1, on, true, 0), button(1, on, false, 0)]).unwrap(), []);
    assert_eq!((editor.chosen(), editor.placing("crate-c")), (Some("crate-c"), Some(crate_c)));
    // Ctrl's keys are told, and Ctrl held lets a drag stand anywhere.
    let ctrl = |usage, modifiers| Heard::Key { usage, pressed: true, repeat: false, modifiers };
    assert_eq!(editor.act(&[ctrl(0x1d, 1), ctrl(0x1d, 3), ctrl(0x1c, 0x10), ctrl(0x16, 1), ctrl(0x15, 1)]).unwrap(), [Did::Undo, Did::Redo, Did::Redo, Did::Save, Did::Run]);
    let to = seen(&editor, Vec3::from(crate_c.at) + y * 1.33);
    editor.act(&[button(1, on, true, 1), Heard::Pointer { x: to.x, y: to.y }]).unwrap();
    let free = editor.placing("crate-c").unwrap().at[1];
    assert!((free - 0.705).abs() < 0.02 && free % 0.25 != 0.0, "{free}");
    // Keys lost in the middle of it: it goes back.
    editor.act(&[Heard::Lost]).unwrap();
    assert_eq!(editor.placing("crate-c"), Some(crate_c));
    editor.quit().unwrap();
}

#[test]
fn what_a_level_says_is_shown_as_its_cook_shows_it_and_undone_is_as_it_was() {
    use ludus_level::{set, Of, Value};
    let text = furnished();
    let dir = Dir::cooked_text("said", &text);
    let level = Level::parse(&text).unwrap();
    let open = |dir: &Dir, level: &Level| {
        let taken = take(&dir.at("cooked"), &dir.at("own")).unwrap();
        let (scene, shown) = worker(&taken.assets);
        (Editor::open(scene, &taken, level, SIZE).unwrap(), shown, taken.surfaces)
    };
    let (mut editor, shown, surfaces) = open(&dir, &level);
    // The cooker tells what each piece's file has, not what the level makes
    // of it.
    let crates: Vec<_> = surfaces.of("crate-a").collect();
    assert_eq!((surfaces.all.len(), crates.len(), crates[0].material.as_str()), (5, 1, "plain"));
    assert!(crates[0].file.colour != level.pieces[2].materials["plain"].colour && crates[0].file.opacity.is_none(), "{crates:?}");

    let plain = shown.now();
    let n = |x: f64| Some(Value::Number(x));
    let ns = |x: &[f64]| Some(Value::Numbers(x.into()));
    type Said<'a> = (Of<'a>, Vec<(&'a [&'a str], Option<Value>)>);
    let all: Vec<Said<'_>> = vec![
        (Of::Level, vec![(&["sky"], ns(&[0.6, 0.3, 0.2]))]),
        (Of::Sun, vec![(&["from"], ns(&[-1.0, 0.5, 0.0])), (&["irradiance"], ns(&[1.0, 3.0, 1.0]))]),
        (Of::View, vec![(&["at"], ns(&[4.0, 3.0, 9.0])), (&["field_of_view"], n(55.0))]),
        (Of::Named("lamp"), vec![(&["power"], ns(&[600.0, 50.0, 40.0])), (&["range"], n(9.0))]),
        (Of::Named("lamp"), vec![(&["spot", "towards"], ns(&[0.0, -1.0, 0.0])), (&["spot", "cone"], ns(&[20.0, 40.0])), (&["spot", "shadow"], Some(Value::Flag(true)))]),
        // Its file's material is the floor's, the ball's and the crates' too.
        (Of::Named("crate-a"), vec![(&["materials", "plain", "colour"], ns(&[0.1, 0.8, 0.2])), (&["materials", "plain", "roughness"], n(0.1)), (&["materials", "plain", "metallic"], n(1.0))]),
        (Of::Named("crate-a"), vec![(&["materials", "plain", "emissive"], ns(&[0.5, 0.0, 0.5]))]),
        (Of::Named("crate-b"), vec![(&["materials", "plain", "colour"], None)]),
    ];
    for (of, changes) in &all {
        let new = edited(&text, &set(&text, *of, changes).unwrap()).unwrap();
        let said = Level::parse(&new).unwrap();
        editor.arrange(&said).unwrap();
        editor.settle().unwrap();
        let now = shown.now();
        assert!(differ(&plain, &now) > 20, "{of:?} {changes:?} looks as it did");
        let again = Dir::cooked_text("said-again", &new);
        let (other, cooked, _) = open(&again, &said);
        let off = apart(&now, &cooked.now());
        assert!(off <= 12, "{of:?} {changes:?}: {off} pixels are not the cooked level's");
        other.quit().unwrap();

        editor.arrange(&level).unwrap();
        editor.settle().unwrap();
        assert_eq!(differ(&plain, &shown.now()), 0, "{of:?} {changes:?}");
    }
    // A light no scene holds leaves the scene whole and the light as it was.
    let far = edited(&text, &set(&text, Of::Named("lamp"), &[(&["range"], n(900_000.0))]).unwrap()).unwrap();
    editor.arrange(&Level::parse(&far).unwrap()).unwrap();
    editor.settle().unwrap();
    assert_eq!(differ(&plain, &shown.now()), 0);
    editor.quit().unwrap();
}

#[test]
fn a_followed_game_is_seen_as_it_plays_and_the_level_stands_again_once_it_is_left() {
    let dir = Dir::cooked("follow");
    let index = Index::decode(&std::fs::read(dir.at("cooked/scene.ludus")).unwrap()).unwrap();
    let (scene, shown) = worker(&dir.at("cooked/assets"));
    let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
    let names: Vec<String> = index.models.iter().map(|model| model.name.clone()).collect();
    let told = |game: &mut Game| -> Vec<(Which, Transform)> {
        names.iter().map(|name| {
            let entity = game.named(name).unwrap();
            ((name.clone(), 0), game.transform(entity).unwrap())
        }).collect()
    };
    let (mut editor, seen_now) = open(&dir);
    let plain = seen_now.now();
    let settle = |editor: &mut Editor| {
        editor.settle().unwrap();
        seen_now.now()
    };
    // The ball falls in the game, and so it does in the editor.
    for frames in [10, 30] {
        for _ in 0..frames {
            game.frame().unwrap();
        }
        game.settle().unwrap();
        editor.follow(Some(told(&mut game))).unwrap();
        let theirs = settle(&mut editor);
        assert_eq!(apart(&shown.now(), &theirs), 0, "after {frames} more frames");
        assert!(apart(&plain, &theirs) > 100);
    }
    let playing = settle(&mut editor);
    // Nothing is dragged then: a press where the ball's upward handle would
    // be only chooses.
    let ball = level().placing("ball").unwrap();
    editor.choose(Some("ball")).unwrap();
    settle(&mut editor);
    let there = editor.bounds("ball").unwrap().centre();
    assert!(there.y < ball.at[1] - 0.1, "{there}");
    let on = seen(&editor, there + Vec3::Y);
    let to = Heard::Pointer { x: on.x, y: on.y - 40.0 };
    let did = editor.act(&[button(1, on, true, 0), to, button(1, on, false, 0)]).unwrap();
    assert!(!did.iter().any(|did| matches!(did, Did::Placed(..))), "{did:?}");
    editor.choose(None).unwrap();
    // The level changes meanwhile: that shows once the game is left.
    let mut other = level();
    other.pieces.iter_mut().find(|piece| piece.name == "ball").unwrap().at[0] += 1.0;
    editor.arrange(&other).unwrap();
    assert_eq!(apart(&playing, &settle(&mut editor)), 0);
    editor.follow(None).unwrap();
    assert!(apart(&plain, &settle(&mut editor)) > 100);
    editor.arrange(&level()).unwrap();
    assert_eq!(differ(&plain, &settle(&mut editor)), 0);
    editor.quit().unwrap();
    game.quit().unwrap();
}

/// An editor of `text`, its picture, and what its cook has.
fn open_text(tag: &str, text: &str) -> (Dir, Editor, Shown) {
    let dir = Dir::cooked_text(tag, text);
    let taken = take(&dir.at("cooked"), &dir.at("own")).unwrap();
    let (scene, shown) = worker(&taken.assets);
    let editor = Editor::open(scene, &taken, &Level::parse(text).unwrap(), SIZE).unwrap();
    (dir, editor, shown)
}

#[test]
fn what_is_new_or_gone_in_a_level_is_shown_as_its_cook_shows_it_and_undone_is_as_it_was() {
    use ludus_level::{add, copy, remove, set, New, Of, Value};
    // Crate-a and crate-b are the same but for their places.
    let text = furnished();
    let level = Level::parse(&text).unwrap();
    let (_dir, mut editor, shown) = open_text("new", &text);
    let plain = shown.now();
    let to = |name: &str, at: [f32; 3]| Placing { at, ..level.placing(name).unwrap() };
    let did = |text: &str, edits: Result<Vec<ludus_level::Edit>, ludus_level::Error>| edited(text, &edits.unwrap()).unwrap();
    let green = |text: &str, name: &str| did(text, set(text, Of::Named(name), &[(&["materials", "plain", "colour"], Some(Value::Numbers(vec![0.1, 0.9, 0.1])))]));
    let copied = did(&text, copy(&text, "crate-a", "crate-a-2", &to("crate-a", [1.5, 0.5, 2.0])));
    let bare = did(&text, remove(&text, Of::Sun));
    let blind = did(&text, remove(&text, Of::View));
    let empty = level.pieces.iter().fold(text.clone(), |text, piece| did(&text, remove(&text, Of::Named(&piece.name))));
    let swapped = text.replace("name = \"ball\"", "name = \"t\"").replace("name = \"crate-a\"", "name = \"ball\"").replace("name = \"t\"", "name = \"crate-a\"");
    let boxed = text.replace("node = \"ball\"", "node = \"cube\"").replace("shape = \"ball\"", "shape = \"box\"");
    assert!(swapped != text && boxed != text);
    let all = [
        ("a copy", copied.clone()),
        ("a turned copy with other colours", green(&did(&text, copy(&text, "crate-c", "x", &to("crate-c", [1.5, 1.5, 2.0]))), "x")),
        ("the first of two in other colours", green(&copied, "crate-a")),
        ("one removed", did(&text, remove(&text, Of::Named("crate-b")))),
        ("one of a kind removed", did(&text, remove(&text, Of::Named("ball")))),
        ("another name", did(&text, set(&text, Of::Named("ball"), &[(&["name"], Some(Value::Text("sphere".into())))]))),
        ("names of two kinds swapped", swapped),
        ("a piece of another's kind", boxed),
        ("a light more", did(&text, add(&text, &New::Light { name: "l", at: [2.0, 2.0, 2.0] }))),
        ("no light", did(&text, remove(&text, Of::Named("lamp")))),
        ("no sun", bare.clone()),
        ("a new sun", did(&bare, add(&bare, &New::Sun))),
        ("no view", blind.clone()),
        ("nothing", empty),
    ];
    for (what, new) in &all {
        let said = Level::parse(new).unwrap();
        editor.arrange(&said).unwrap();
        editor.settle().unwrap();
        let now = shown.now();
        let looks = differ(&plain, &now);
        // The template's sun is the one a new one is.
        assert!(if ["another name", "names of two kinds swapped", "a new sun"].contains(what) { looks == 0 } else { looks > 20 }, "{what}: {looks} pixels changed");
        let (_dir, other, cooked) = open_text("new-again", new);
        let off = apart(&now, &cooked.now());
        assert!(off <= 12, "{what}: {off} pixels are not the cooked level's");
        other.quit().unwrap();
        for piece in &said.pieces {
            assert_eq!(editor.placing(&piece.name), Some(Placing::from(piece)), "{what}");
        }
        assert_eq!(level.pieces.iter().filter(|p| editor.placing(&p.name).is_some()).count(), level.pieces.iter().filter(|p| said.placing(&p.name).is_some()).count(), "{what}");

        // From one to the next as well as back to the first.
        if !what.starts_with("no") {
            editor.arrange(&level).unwrap();
            editor.settle().unwrap();
            assert_eq!(differ(&plain, &shown.now()), 0, "{what}");
        }
    }
    editor.arrange(&level).unwrap();
    editor.settle().unwrap();
    assert_eq!(differ(&plain, &shown.now()), 0);
    // The choice keeps to its thing under a new name, and goes with it.
    editor.choose(Some("ball")).unwrap();
    editor.arrange(&Level::parse(&all[5].1).unwrap()).unwrap();
    assert_eq!((editor.chosen(), editor.bounds("ball")), (Some("sphere"), None));
    editor.arrange(&Level::parse(&all[4].1).unwrap()).unwrap();
    assert_eq!(editor.chosen(), None);
    // A click finds a copy by its own name, and what is away not at all.
    editor.arrange(&Level::parse(&copied).unwrap()).unwrap();
    let at = seen(&editor, Vec3::new(1.5, 0.5, 2.0));
    assert_eq!(editor.act(&[button(1, at, true, 0), button(1, at, false, 0)]).unwrap(), [Did::Chose(vec!["crate-a-2".into()])]);
    editor.arrange(&level).unwrap();
    let hit = editor.act(&[button(1, at, true, 0), button(1, at, false, 0)]).unwrap();
    assert_eq!(hit, [Did::Chose(vec!["floor".into()])]);
    // A piece of a file that was never cooked waits for a cook.
    let other = text.replace("node = \"ball\"", "node = \"cone\"").replace("name = \"ball\"", "name = \"new\"");
    editor.arrange(&Level::parse(&other).unwrap()).unwrap();
    assert_eq!((editor.placing("new"), editor.placing("ball")), (None, None));
    editor.quit().unwrap();
}

#[test]
fn a_thing_is_dragged_by_itself_set_down_and_copied_and_new_things_go_where_one_looks() {
    use ludus_edit::Ask;
    let text = furnished();
    let level = Level::parse(&text).unwrap();
    let (_dir, mut editor, _shown) = open_text("itself", &text);
    let stands = |name: &str| level.placing(name).unwrap();
    // The first press chooses and drags nothing, the next one drags it over
    // the ground.
    let on = Vec3::new(2.75, 1.25, 0.55);
    let (from, to) = (seen(&editor, on), seen(&editor, on + Vec3::new(-2.0, 0.0, 1.0)));
    let drag = |from: Vec2, to: Vec2| [button(1, from, true, 0), Heard::Pointer { x: to.x, y: to.y }, button(1, to, false, 0)];
    assert_eq!(editor.act(&drag(from, to)).unwrap(), [Did::Chose(vec!["crate-b".into()])]);
    let moved = Placing { at: [1.0, 1.5, 1.0], ..stands("crate-b") };
    // The point under the pointer is on the crate, wherever on it.
    let did = editor.act(&drag(from, to)).unwrap();
    let [Did::Placed(all)] = did.as_slice() else { panic!("{did:?}") };
    let [(who, at)] = all.as_slice() else { panic!("{all:?}") };
    assert!(who == "crate-b" && at.at[1] == moved.at[1] && Vec3::from(at.at).distance(moved.at.into()) < 0.4, "{at:?}");
    assert!(at.at[0] % 0.25 == 0.0 && at.at[2] % 0.25 == 0.0, "{at:?}");
    // A click on it moves nothing, and with another tool neither does a drag.
    let at = seen(&editor, editor.bounds("crate-b").unwrap().centre());
    assert_eq!(editor.act(&[button(1, at, true, 0), Heard::Pointer { x: at.x + 1.0, y: at.y }, button(1, at, false, 0)]).unwrap(), []);
    editor.take_tool(Tool::Turn).unwrap();
    assert_eq!(editor.act(&drag(at, at + Vec2::new(0.0, 14.0))).unwrap(), []);
    editor.take_tool(Tool::Move).unwrap();

    // Set down: on the floor, on another crate, and nowhere.
    editor.arrange(&level).unwrap();
    let end = key(0x4d);
    editor.choose(Some("ball")).unwrap();
    assert_eq!(editor.act(&[end]).unwrap(), [Did::Placed(vec![("ball".into(), Placing { at: [0.0, 0.5, 0.0], ..stands("ball") })])]);
    assert_eq!(editor.placing("ball").unwrap().at, [0.0, 0.5, 0.0]);
    editor.choose(Some("crate-b")).unwrap();
    let mut up = level.clone();
    up.pieces.iter_mut().find(|p| p.name == "crate-b").unwrap().at[1] = 4.0;
    editor.arrange(&up).unwrap();
    assert_eq!(editor.act(&[end]).unwrap(), [Did::Placed(vec![("crate-b".into(), stands("crate-b"))])]);
    for (name, says) in [("floor", "nothing below"), ("lamp", "nothing to stand on")] {
        editor.choose(Some(name)).unwrap();
        assert!(matches!(editor.act(&[end]).unwrap().as_slice(), [Did::Not(why)] if why.contains(says)), "{name}");
    }
    // Copied: beside it, clear of it, and not where one stands already.
    let ctrl_d = Heard::Key { usage: 0x07, pressed: true, repeat: false, modifiers: 1 };
    editor.arrange(&level).unwrap();
    editor.choose(Some("crate-a")).unwrap();
    assert_eq!(editor.act(&[ctrl_d]).unwrap(), [Did::Copy(vec![("crate-a".into(), Placing { at: [4.0, 0.5, 0.0], ..stands("crate-a") })])]);
    // A key held down does it once.
    let held = |usage, modifiers| Heard::Key { usage, pressed: true, repeat: true, modifiers };
    assert_eq!(editor.act(&[held(0x07, 1), held(0x4d, 0), held(0x4c, 0), held(0x1d, 1)]).unwrap(), [Did::Undo]);
    let mut two = level.clone();
    let mut second = level.pieces[2].clone();
    (second.name, second.at) = ("x".into(), [4.0, 0.5, 0.0]);
    two.pieces.push(second);
    editor.arrange(&two).unwrap();
    assert_eq!(editor.ask(Ask::Copy).unwrap(), Some(Did::Copy(vec![("crate-a".into(), Placing { at: [5.0, 0.5, 0.0], ..stands("crate-a") })])));
    assert_eq!(editor.act(&[key(0x4c)]).unwrap(), [Did::Remove(vec!["crate-a".into()])]);
    editor.choose(Some("lamp")).unwrap();
    assert_eq!(editor.ask(Ask::Copy).unwrap(), Some(Did::Copy(vec![("lamp".into(), Placing { at: [0.0, 1.5, 2.0], ..stands("lamp") })])));
    editor.choose(None).unwrap();
    assert_eq!(editor.act(&[ctrl_d, key(0x4c), end]).unwrap(), []);
    // A light over what is looked at; and the view of it, as a level's.
    editor.choose(Some("crate-c")).unwrap();
    editor.frame();
    let at = editor.bounds("crate-c").unwrap().centre();
    let Some(Did::Light(light)) = editor.ask(Ask::Light).unwrap() else { panic!() };
    assert!((Vec3::from(light) - at - Vec3::Y * 2.0).abs().max_element() <= 0.126 && light[0] % 0.25 == 0.0, "{light:?}");
    let was = editor.view();
    let Some(Did::View { at, look_at, field_of_view }) = editor.ask(Ask::View).unwrap() else { panic!() };
    let mut viewed = level.clone();
    let view = viewed.view.as_mut().unwrap();
    (view.at, view.look_at, view.field_of_view) = (at, look_at, field_of_view);
    editor.home();
    editor.arrange(&viewed).unwrap();
    let now = editor.view();
    assert!(now.origin.distance(was.origin) < 0.002 && now.rotation.dot(was.rotation).abs() > 0.99999, "{was:?} {now:?}");
    // While a game is followed it alone moves things.
    editor.follow(Some(Vec::new())).unwrap();
    assert!(matches!(editor.ask(Ask::Down).unwrap(), Some(Did::Not(_))));
    editor.quit().unwrap();
}

#[test]
fn several_are_chosen_moved_turned_sized_copied_set_down_and_removed_as_one() {
    use ludus_edit::Ask;
    const SHIFT: u8 = 0x02;
    let text = furnished();
    let level = Level::parse(&text).unwrap();
    let (_dir, mut editor, shown) = open_text("several", &text);
    let plain = shown.now();
    let stands = |name: &str| level.placing(name).unwrap();
    let names = |all: &[&str]| all.iter().map(|name| (*name).to_owned()).collect::<Vec<String>>();
    let middle = |editor: &Editor, name: &str| seen(editor, editor.bounds(name).unwrap().centre());
    let click = |at: Vec2, modifiers| [button(1, at, true, modifiers), button(1, at, false, modifiers)];

    // With Shift a press adds one, or takes it back out; on nothing it
    // changes nothing.
    let (ball, tipped) = (middle(&editor, "ball"), middle(&editor, "crate-c"));
    assert_eq!(editor.act(&click(ball, 0)).unwrap(), [Did::Chose(names(&["ball"]))]);
    assert_eq!(editor.act(&click(tipped, SHIFT)).unwrap(), [Did::Chose(names(&["ball", "crate-c"]))]);
    assert_eq!(editor.act(&click(Vec2::ONE, SHIFT)).unwrap(), []);
    assert_eq!(editor.act(&click(ball, SHIFT)).unwrap(), [Did::Chose(names(&["crate-c"]))]);

    // A frame drawn with Shift adds what is wholly in it: the two crates,
    // and not the floor under them.
    editor.choose(None).unwrap();
    let pair = names(&["crate-a", "crate-b"]);
    let corners: Vec<Vec2> = pair.iter().flat_map(|name| editor.bounds(name).unwrap().corners()).map(|at| seen(&editor, at)).collect();
    let low = corners.iter().copied().reduce(Vec2::min).unwrap() - 3.0;
    let high = corners.iter().copied().reduce(Vec2::max).unwrap() + 3.0;
    let frame = |a: Vec2, b: Vec2| [button(1, a, true, SHIFT), Heard::Pointer { x: b.x, y: b.y }];
    assert_eq!(editor.act(&frame(high, low)).unwrap(), []);
    editor.settle().unwrap();
    let drawn = shown.now();
    let lit = |x: f32, y: f32| {
        let [r, g, b, _] = drawn[(y.round() as i32 * SIZE.0 as i32 + x.round() as i32) as usize];
        r > 0.8 && g < 0.6 && b < 0.3
    };
    let along = (0..20).filter(|k| (-1..=1).any(|off| lit(low.x + (high.x - low.x) * *k as f32 / 20.0, low.y + off as f32))).count();
    assert!(along >= 18, "{along} of 20 places on the frame's edge glow");
    // Escape takes the frame away, and what it would have chosen.
    assert_eq!(editor.act(&[key(0x29), button(1, low, false, SHIFT)]).unwrap(), []);
    editor.settle().unwrap();
    assert_eq!((editor.chosen(), differ(&plain, &shown.now())), (None, 0));
    editor.act(&frame(high, low)).unwrap();
    assert_eq!(editor.act(&[button(1, low, false, SHIFT)]).unwrap(), [Did::Chose(pair.clone())]);

    // Dragged by either, by a ring and by the corner: both go, and stand
    // as the text that is told of it cooks.
    let on = |name: &str, by: Vec3| Vec3::from(stands(name).at) + by;
    let every = Vec3::ONE.normalize();
    let ring = |editor: &Editor, degrees: f32| {
        // Of several, the ring goes round all of them from the last one's
        // own place.
        let at = on("crate-b", Vec3::ZERO);
        let corners = pair.iter().flat_map(|name| editor.bounds(name).unwrap().corners());
        let radius = corners.map(|c| c.distance(at)).fold(0.0, f32::max) * 1.1;
        at + Vec3::new(degrees.to_radians().sin(), 0.0, degrees.to_radians().cos()) * radius.max(editor.view().origin.distance(at) * 0.13)
    };
    let far = |editor: &Editor| {
        let at = on("crate-b", Vec3::ZERO);
        pair.iter().flat_map(|name| editor.bounds(name).unwrap().corners()).map(|c| (c - at).dot(every)).fold(0.0, f32::max)
    };
    for tool in [Tool::Move, Tool::Turn, Tool::Size] {
        editor.take_tool(tool).unwrap();
        let (from, to) = match tool {
            Tool::Move => (Vec3::new(2.75, 1.25, 0.55), Vec3::new(1.75, 1.25, 1.55)),
            Tool::Turn => (ring(&editor, 20.0), ring(&editor, 62.0)),
            Tool::Size => (on("crate-b", every * (far(&editor) + 0.3)), on("crate-b", every * (far(&editor) + 0.3) * 1.25)),
        };
        let (from, to) = (seen(&editor, from), seen(&editor, to));
        let held = [button(1, from, true, 0), Heard::Pointer { x: to.x, y: to.y }];
        editor.act(&held).unwrap();
        assert!(pair.iter().any(|name| editor.placing(name) != level.placing(name)), "{tool:?}: they did not follow the pointer");
        assert_eq!(editor.act(&[key(0x29), button(1, to, false, 0)]).unwrap(), []);
        assert!(pair.iter().all(|name| editor.placing(name) == level.placing(name)), "{tool:?}: given back");
        editor.act(&held).unwrap();
        let did = editor.act(&[button(1, to, false, 0)]).unwrap();
        let [Did::Placed(all)] = did.as_slice() else { panic!("{tool:?}: {did:?}") };
        let place = |name: &str| all.iter().find(|(who, _)| who == name).map_or(stands(name), |(_, at)| *at);
        let (a, b, was) = (place("crate-a"), place("crate-b"), stands("crate-b"));
        // They stand to each other as they did.
        let apart_was = Vec3::from(stands("crate-a").at) - Vec3::from(was.at);
        let apart_now = Vec3::from(a.at) - Vec3::from(b.at);
        match tool {
            Tool::Move => assert!(b.at != was.at && b.at[0] % 0.25 == 0.0 && apart_now.distance(apart_was) < 1e-3, "{all:?}"),
            Tool::Turn => {
                assert_eq!((b.at, b.turn), (was.at, [0.0, was.turn[1] + 45.0, 0.0]));
                assert_eq!(a.turn[1], stands("crate-a").turn[1] + 45.0);
                assert!(apart_now.distance(Quat::from_rotation_y(45f32.to_radians()) * apart_was) < 1e-3, "{all:?}");
            }
            Tool::Size => {
                assert!(b.at == was.at && b.scale[0] > was.scale[0] * 1.1, "{all:?}");
                assert!(apart_now.distance(apart_was * (b.scale[0] / was.scale[0])) < 1e-3, "{all:?}");
            }
        }
        editor.choose(None).unwrap();
        editor.settle().unwrap();
        let here = shown.now();
        let all: Vec<(&str, Placing)> = all.iter().map(|(name, at)| (name.as_str(), *at)).collect();
        let new = edited(&text, &ludus_level::place_all(&text, &all).unwrap()).unwrap();
        let (_dir, other, cooked) = open_text("several-again", &new);
        let off = apart(&here, &cooked.now());
        assert!(off <= 12, "{tool:?}: {off} pixels are not the cooked level's");
        other.quit().unwrap();
        editor.arrange(&level).unwrap();
        editor.choose(pair.iter().map(String::as_str)).unwrap();
    }
    editor.take_tool(Tool::Move).unwrap();

    // Set down as they stand to each other: the lower is stopped first. The
    // lamp goes with them.
    let mut up = level.clone();
    for piece in up.pieces.iter_mut().filter(|piece| pair.contains(&piece.name)) {
        piece.at[1] += 2.5;
    }
    editor.arrange(&up).unwrap();
    editor.choose(["lamp", "crate-b", "crate-a"]).unwrap();
    let down = editor.act(&[key(0x4d)]).unwrap();
    let lamp = Placing { at: [-1.0, -1.0, 2.0], ..stands("lamp") };
    assert_eq!(down, [Did::Placed(vec![("lamp".into(), lamp), ("crate-b".into(), stands("crate-b")), ("crate-a".into(), stands("crate-a"))])]);
    // Copied, clear of all of them and by as much each.
    editor.arrange(&level).unwrap();
    editor.choose(pair.iter().map(String::as_str)).unwrap();
    let Some(Did::Copy(copies)) = editor.ask(Ask::Copy).unwrap() else { panic!() };
    let by: Vec<Vec3> = copies.iter().map(|(name, at)| Vec3::from(at.at) - Vec3::from(stands(name).at)).collect();
    assert!(copies.len() == 2 && by[0].distance(by[1]) < 1e-3 && by[0].x >= 1.0 && by[0].y == 0.0, "{copies:?}");
    // A press on one of them that drags nothing chooses it alone.
    let at = middle(&editor, "crate-b");
    assert_eq!(editor.act(&click(at, 0)).unwrap(), [Did::Chose(names(&["crate-b"]))]);
    // Everything, and what is left of it once some are gone.
    let all: Vec<String> = level.pieces.iter().map(|p| p.name.clone()).chain(["lamp".into()]).collect();
    let ctrl_a = Heard::Key { usage: 0x04, pressed: true, repeat: false, modifiers: 1 };
    let did = editor.act(&[ctrl_a]).unwrap();
    let [Did::Chose(now)] = did.as_slice() else { panic!("{did:?}") };
    assert_eq!((now.first().map(String::as_str), now.len()), (Some("crate-b"), all.len()));
    let did = editor.act(&[key(0x4c)]).unwrap();
    assert!(matches!(did.as_slice(), [Did::Remove(gone)] if gone.len() == all.len()), "{did:?}");
    let mut less = level.clone();
    less.pieces.retain(|piece| !pair.contains(&piece.name));
    editor.arrange(&less).unwrap();
    assert_eq!(editor.all_chosen().count(), all.len() - 2);
    // Chosen one after the other they leave no more of a mark than none.
    editor.arrange(&level).unwrap();
    editor.choose(None).unwrap();
    editor.settle().unwrap();
    assert_eq!(differ(&plain, &shown.now()), 0);
    editor.quit().unwrap();
}

#[test]
fn a_new_piece_goes_where_one_looks_and_stands_on_what_is_there() {
    let text = furnished();
    let level = Level::parse(&text).unwrap();
    let (_dir, mut editor, _shown) = open_text("stand", &text);
    // Of side one, about a point a quarter over its foot.
    let shape = Bounds { low: Vec3::new(-0.5, -0.25, -0.5), high: Vec3::new(0.5, 0.75, 0.5) };
    let stood = |editor: &mut Editor| match editor.stand_new(shape).unwrap() {
        Did::Piece(at) => at,
        other => panic!("{other:?}"),
    };
    // On the crate that is looked at, whichever of its sides shows.
    editor.choose(Some("crate-b")).unwrap();
    editor.frame();
    let top = editor.bounds("crate-b").unwrap().high.y;
    let at = stood(&mut editor);
    assert!((at[1] - 0.25 - top).abs() < 2e-3 && at[0] % 0.25 == 0.0 && at[2] % 0.25 == 0.0, "{at:?} on {top}");
    assert!(Vec3::from(at).with_y(0.0).distance(Vec3::from(level.placing("crate-b").unwrap().at).with_y(0.0)) < 1.0, "{at:?}");
    // On the floor where nothing else is.
    let mut bare = level.clone();
    bare.pieces.retain(|piece| piece.name == "floor");
    editor.arrange(&bare).unwrap();
    let floor = editor.bounds("floor").unwrap().high.y;
    let at = stood(&mut editor);
    assert!((at[1] - 0.25 - floor).abs() < 2e-3, "{at:?} on {floor}");
    // With nothing there at all, where the eye looks.
    bare.pieces.clear();
    editor.arrange(&bare).unwrap();
    let at = stood(&mut editor);
    assert!(at.iter().all(|x| x.abs() < 100.0), "{at:?}");
    editor.quit().unwrap();
    // A new level, in which nothing stands, is a level to be shown too.
    let (_dir, mut editor, _shown) = open_text("fresh", &ludus_level::fresh(&level).unwrap());
    assert_eq!(stood(&mut editor)[1], 0.25);
    editor.quit().unwrap();
}

/// The level of a whole game (`lamplighter/`): it opens as it is, and one
/// of its lanterns moved here stands there once it is cooked again.
#[test]
fn a_whole_games_level_opens_and_a_lantern_moved_in_it_is_where_it_cooks() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lamplighter/level.toml").canonicalize().unwrap();
    let text = std::fs::read_to_string(&source).unwrap();
    let level = Level::parse(&text).unwrap();
    let open = |dir: &Dir, level: &Level| {
        let taken = take(&dir.at("cooked"), &dir.at("own")).unwrap();
        let (scene, shown) = worker(&taken.assets);
        (Editor::open(scene, &taken, level, SIZE).unwrap(), shown)
    };
    let dir = Dir::cooked_beside("whole", &text, &source);
    let (mut editor, shown) = open(&dir, &level);
    for thing in level.pieces.iter().map(|piece| &piece.name).chain(level.lights.iter().map(|light| &light.name)) {
        assert_eq!(editor.placing(thing), level.placing(thing), "{thing}");
        assert!(editor.bounds(thing).is_some(), "{thing} is nowhere");
    }
    let plain = shown.now();
    let was = level.placing("lantern-1").unwrap();
    let moved = Placing { at: [was.at[0] - 1.5, was.at[1], was.at[2] + 1.0], ..was };
    let new = edited(&text, &place(&text, "lantern-1", &moved).unwrap()).unwrap();
    let level = Level::parse(&new).unwrap();
    editor.arrange(&level).unwrap();
    editor.settle().unwrap();
    let here = shown.now();
    assert!(differ(&plain, &here) > 20, "the lantern did not move");
    let again = Dir::cooked_beside("whole-again", &new, &source);
    let (other, cooked) = open(&again, &level);
    let off = apart(&here, &cooked.now());
    assert!(off <= 12, "{off} pixels are not the cooked level's");
    other.quit().unwrap();
    editor.quit().unwrap();
}
