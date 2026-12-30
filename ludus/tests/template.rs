//! The game that `cargo atrium new --template game` writes: its level,
//! cooked, played by its own rules against a real worker in this process.
//! Needs `sh ludus-render/shaders/build.sh`, a Vulkan adapter, and
//! `ludus-cook` named in LUDUS_COOK.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use atrium_inspect::{encode, Ask, Decoder, Link, Place, Tell, Value};
use fresco_3d::Assets;
use ludus::live::Live;
use ludus::prelude::*;
use ludus::Index;
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::Renderer;
use ludus_scene::Scene;

#[path = "../../sdk/templates/game/src/rules.rs"]
mod rules;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn game(level: &Path) -> Game {
    let index = Index::decode(&std::fs::read(level.join("scene.ludus")).unwrap()).unwrap();
    let assets = Assets::new(std::fs::File::open(level.join("assets")).unwrap().into());
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders"))).unwrap();
        let mut renderer = Renderer::new(Vulkan::new(320, 180).expect("a Vulkan adapter"), &files.shaders(), 1024).unwrap();
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 24, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, _| Ok(())).unwrap();
    });
    let mut game = Game::open(Scene::connect(ours).unwrap(), &index, Clock::Stepped).unwrap();
    rules::rules(&mut game).unwrap();
    game
}

#[test]
fn a_new_projects_level_cooks_and_plays_by_its_rules() {
    let dir = Dir(std::env::temp_dir().join(format!("ludus-template-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let cooker = std::env::var_os("LUDUS_COOK").expect("LUDUS_COOK names ludus-cook");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/templates/game/level.toml");
    let cook = Command::new(cooker).arg(source).arg(&dir.0).output().unwrap();
    assert!(cook.status.success(), "{}", String::from_utf8_lossy(&cook.stderr));
    let said = String::from_utf8_lossy(&cook.stdout);
    assert!(!said.contains("left out"), "a new project's level cooks without a remark: {said}");

    let mut game = game(&dir.0);
    let ball = game.named("ball").unwrap();
    let start = game.transform(ball).unwrap().translation;
    let run = |game: &mut Game, frames: u32| {
        for _ in 0..frames {
            game.frame().unwrap();
        }
        game.transform(ball).unwrap().translation
    };
    // Left alone it drops and lies on the floor, and so do the crates.
    let rest = run(&mut game, 180);
    assert!((rest.y - 0.5).abs() < 0.05 && rest.x.abs() < 0.05 && rest.z.abs() < 0.05, "{rest}");
    for (name, y) in [("crate-a", 0.5), ("crate-b", 1.5), ("crate-c", 0.375)] {
        let crate_ = game.named(name).unwrap();
        let at = game.transform(crate_).unwrap().translation;
        assert!((at.y - y).abs() < 0.05, "{name}: {at}");
    }
    // Pushed away from the player it rolls that way, off the edge, and
    // is put back.
    game.input().press(Button::UP);
    let rolling = run(&mut game, 60);
    assert!(rolling.z < rest.z - 1.0 && (rolling.y - 0.5).abs() < 0.05, "{rolling}");
    let mut lowest = rolling.y;
    let mut back = false;
    for _ in 0..1200 {
        let at = run(&mut game, 1);
        lowest = lowest.min(at.y);
        if lowest < -5.0 && at.distance(start) < 0.5 {
            back = true;
            break;
        }
    }
    assert!(back, "the ball fell to {lowest} and was not put back");
    game.input().release(Button::UP);
    // R puts it back too.
    run(&mut game, 120);
    game.input().press(Button::LEFT);
    let away = run(&mut game, 60);
    game.input().release(Button::LEFT);
    assert!(away.x < start.x - 1.0, "{away}");
    game.input().press(Button::AGAIN);
    let back = run(&mut game, 2);
    assert!(back.distance(start) < 0.1, "{back}");
    game.input().release(Button::AGAIN);

    // An editor follows it, and changes how hard a push is.
    let (ours, theirs) = UnixStream::pair().unwrap();
    let mut editor = Editor { stream: ours, rx: Decoder::default() };
    editor.stream.set_nonblocking(true).unwrap();
    let mut live = Live::over(Link::new(theirs).unwrap(), &mut game);
    let told = editor.told();
    let [Tell::Game { level: _, values, things }] = &told[..] else { panic!("{told:?}") };
    assert_eq!(values[..], [("push".to_owned(), Value::Number(0.05))]);
    let which = |name: &str| u32::try_from(things.iter().position(|thing| thing == name).unwrap()).unwrap();
    run(&mut game, 120);
    let speed = |game: &Game| game.velocity(ball).unwrap().z;
    game.input().press(Button::UP);
    // One frame of a push, and one of a push ten times as hard: the very
    // frame after the change.
    let mut frame = |game: &mut Game| {
        let was = speed(game);
        live.hear(game).unwrap();
        game.frame().unwrap();
        live.tell(game);
        speed(game) - was
    };
    let soft = frame(&mut game);
    editor.ask(&Ask::Value { name: "push".into(), value: Value::Number(0.5) });
    let hard = frame(&mut game);
    // The floor takes as much of the one as of the other.
    assert!(soft < 0.0 && (9.0..16.0).contains(&(hard / soft)), "{soft} then {hard}");
    assert_eq!(game.values().number("push"), Ok(0.5));
    assert_eq!(editor.told(), [], "a value that is taken is not spoken of");

    // What the game cannot take stays as it is, and is said.
    for (name, value) in [("push", Value::Text("hard".into())), ("push", Value::Number(f64::NAN)), ("pull", Value::Number(1.0))] {
        editor.ask(&Ask::Value { name: name.into(), value });
        frame(&mut game);
        let told = editor.told();
        assert!(matches!(&told[..], [Tell::Kept { name: kept, .. }] if kept == name), "{told:?}");
    }
    assert_eq!(game.values().number("push"), Ok(0.5));
    assert!(!game.values().has("pull"));

    // Asked to, it tells where everything is, and then what moves alone.
    editor.ask(&Ask::Follow(true));
    frame(&mut game);
    let told = editor.told();
    let [Tell::Places(all)] = &told[..] else { panic!("{told:?}") };
    assert_eq!(all.len(), things.len());
    let at = |places: &[Place], thing| places.iter().find(|place| place.thing == thing).map(|place| place.at);
    assert_eq!(at(all, which("ball")), Some(game.transform(ball).unwrap().translation.into()));
    std::thread::sleep(Duration::from_millis(40));
    frame(&mut game);
    let told = editor.told();
    let [Tell::Places(moved)] = &told[..] else { panic!("{told:?}") };
    assert_eq!(at(moved, which("ball")), Some(game.transform(ball).unwrap().translation.into()));
    assert_eq!(at(moved, which("floor")), None);
    editor.ask(&Ask::Follow(false));
    std::thread::sleep(Duration::from_millis(40));
    frame(&mut game);
    assert_eq!(editor.told(), []);

    // The level it plays can be asked for again; one it has not is said.
    editor.ask(&Ask::Level(String::new()));
    frame(&mut game);
    assert_eq!(editor.told(), []);
    editor.ask(&Ask::Level("2-marsh".into()));
    frame(&mut game);
    let told = editor.told();
    assert!(matches!(&told[..], [Tell::Kept { name, .. }] if name == "level"), "{told:?}");

    // A frame that is none ends the link; the game goes on.
    editor.stream.write_all(&[1, 0, 0, 0, 0xff]).unwrap();
    assert!(live.hear(&mut game).is_err());
    run(&mut game, 1);
    game.quit().unwrap();
}

/// The editor's end of the link.
struct Editor {
    stream: UnixStream,
    rx: Decoder,
}
impl Editor {
    fn ask(&mut self, ask: &Ask) {
        self.stream.write_all(&encode(ask).unwrap()).unwrap();
    }
    fn told(&mut self) -> Vec<Tell> {
        let mut buf = [0; 65536];
        while let Ok(n @ 1..) = self.stream.read(&mut buf) {
            self.rx.push(&buf[..n]);
        }
        std::iter::from_fn(|| self.rx.next().unwrap()).collect()
    }
}
