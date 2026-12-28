//! The game that `cargo atrium new --template game` writes: its level,
//! cooked, played by its own rules against a real worker in this process.
//! Needs `sh ludus-render/shaders/build.sh`, a Vulkan adapter, and
//! `ludus-cook` named in LUDUS_COOK.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use fresco_3d::Assets;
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
    // The space bar puts it back too.
    run(&mut game, 120);
    game.input().press(Button::LEFT);
    let away = run(&mut game, 60);
    game.input().release(Button::LEFT);
    assert!(away.x < start.x - 1.0, "{away}");
    game.input().press(Button::ACTION);
    let back = run(&mut game, 2);
    assert!(back.distance(start) < 0.1, "{back}");
    game.quit().unwrap();
}
