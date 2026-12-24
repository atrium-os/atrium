//! The runtime against a real worker in this process: a level built from a
//! hand-written index, simulated, and drawn through the scene API. Needs
//! `sh ludus-render/shaders/build.sh` and a Vulkan adapter.

use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use fresco_3d::{cook_geometry, Assets};
use ludus::prelude::*;
use ludus::{Index, Link};
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::{Renderer, Shaders};
use ludus_scene::index::{self, Camera, Material, Model, Shape, Sun};
use ludus_scene::Scene;

fn spirv(name: &str) -> Vec<u32> {
    let path = format!("{}/../ludus-render/shaders/{name}.spv", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{path}: {e}; run `sh ludus-render/shaders/build.sh`"));
    bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()
}

struct Store(std::path::PathBuf);
impl Store {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ludus-game-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, bytes: &[u8]) -> [u8; 32] {
        let hash = aqueduct::cas::hash(bytes);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(self.0.join(name), bytes).unwrap();
        hash
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

/// A cube from -1 to 1, cooked.
fn cube() -> Vec<u8> {
    let mut positions = Vec::new();
    for i in 0..8u32 {
        let side = |bit: u32| if i >> bit & 1 == 1 { 1.0 } else { -1.0 };
        positions.push([side(0), side(1), side(2)]);
    }
    let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
    let triangles: Vec<[u32; 3]> = quads.iter().flat_map(|q| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]]).collect();
    cook_geometry(&positions, &triangles, None, None).unwrap()
}

/// A slab whose top is the plane y = 0, a ball of radius half a metre
/// three metres up, and a marker with no body.
fn level(geometry: [u8; 32]) -> Index {
    let model = |name: &str, translation, scale, body, shape| Model {
        name: name.into(),
        geometry: 0,
        material: if name == "ball" { 1 } else { 0 },
        translation,
        rotation: [0., 0., 0., 1.],
        scale,
        body,
        shape,
    };
    Index {
        environment: [0.3, 0.35, 0.4],
        camera: Some(Camera { origin: [0., 3., 12.], rotation: [0., 0., 0., 1.], field_of_view: 0.7, aspect: 16. / 9. }),
        sun: Some(Sun { direction: [0.3, 0.9, 0.3162], irradiance: [3.; 3] }),
        geometries: vec![geometry],
        textures: vec![],
        materials: vec![
            Material { base_colour: [0.6; 3], texture: None },
            Material { base_colour: [0.8, 0.1, 0.1], texture: None },
        ],
        models: vec![
            model("ground", [0., -0.5, 0.], [10., 0.5, 10.], index::Body::Fixed, Shape::Box { centre: [0.; 3], half: [1.; 3] }),
            model("ball", [0., 3., 0.], [0.5; 3], index::Body::Dynamic, Shape::Ball { centre: [0.; 3], radius: 1. }),
            model("marker", [-4., 1., 0.], [0.2; 3], index::Body::None, Shape::None),
        ],
    }
}

/// A worker for `store` on its own thread. The receiver gets the number of
/// frames it presented when its owner has gone.
fn worker(store: &Store) -> (Scene, mpsc::Receiver<u64>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (vertex, fragment, shadow) = (spirv("scene.vert"), spirv("scene.frag"), spirv("shadow.vert"));
        let device = Vulkan::new(320, 180).expect("a Vulkan adapter");
        let shaders = Shaders { scene_vertex: &vertex, scene_fragment: &fragment, shadow_vertex: &shadow };
        let mut renderer = Renderer::new(device, &shaders, 1024).unwrap();
        let mut frames = 0;
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 20, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, _| { frames += 1; Ok(()) }).unwrap();
        tx.send(frames).unwrap();
    });
    (Scene::connect(ours).unwrap(), rx)
}

/// The game's one rule: the held direction pushes the ball.
fn steer(input: Res<Input>, mut physics: ResMut<Physics>, balls: Query<(&Body, &Name)>) {
    let push = Vec3::new(input.axis(Button::LEFT, Button::RIGHT), 0.0, input.axis(Button::UP, Button::DOWN));
    for (body, name) in &balls {
        if name.as_str() == "ball" && push != Vec3::ZERO {
            physics.push(*body, push * 0.05);
        }
    }
}

fn play(tag: &str, hold: Option<Button>) -> (Vec3, Vec<(u64, u64)>, u64) {
    let store = Store::new(tag);
    let cube = cube();
    let geometry = store.put(&cube);
    let (scene, frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    game.app.add_systems(FixedUpdate, steer.in_set(Simulate::Control));
    let ball = game.named("ball").unwrap();
    let marker = game.named("marker").unwrap();
    assert!(game.named("nobody").is_none());

    // Opening sent the level and committed it once. The one geometry is on
    // the device, once: 8 positions with UVs at 20 bytes, 36 indices.
    let after_open = game.link_mut().scene().stats().unwrap();
    assert_eq!(after_open.device_bytes, 8 * 20 + 36 * 4);
    assert_eq!(game.link().commits, 1);
    let opened_bytes = game.link().sent_bytes();
    assert!(opened_bytes < 2048, "a level of three models is named in {opened_bytes} bytes");

    // Half a second of free fall, by the integrator's own sum. Each of the
    // 30 steps is four sub-steps of 1/240 s, and each sub-step first adds
    // g/240 to the speed, then moves by speed/240.
    let mut per_frame = Vec::new();
    for _ in 0..30 {
        game.frame().unwrap();
        per_frame.push((game.link().last_placements, game.link().last_bytes));
    }
    let fallen = game.transform(ball).unwrap().translation.y;
    let expected = 3.0 - 9.81 / (240.0 * 240.0) * (120.0 * 121.0 / 2.0);
    assert!((fallen - expected).abs() < 0.01, "ball at y = {fallen}, free fall gives {expected}");
    assert_eq!(game.link().commits, 31, "one commit a frame while something moves");

    if let Some(button) = hold {
        game.input().press(button);
    }
    for _ in 0..150 {
        game.frame().unwrap();
        per_frame.push((game.link().last_placements, game.link().last_bytes));
    }
    if let Some(button) = hold {
        game.input().release(button);
    }
    let at = game.transform(ball).unwrap().translation;
    assert_eq!(game.transform(marker).unwrap().translation, Vec3::new(-4., 1., 0.));

    // Moving sent placements and nothing else: the device holds what it held.
    let stats = game.link_mut().scene().stats().unwrap();
    assert_eq!(stats.device_bytes, after_open.device_bytes, "no geometry went to the device for a move");
    let commits = game.link().commits;
    assert!(stats.shown <= commits && stats.shown + 1 >= commits, "the worker is at most one version behind");
    let (announced, shown) = game.quit().unwrap();
    let presented = frames.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(announced, presented);
    assert_eq!(shown, commits);
    (at, per_frame, commits)
}

#[test]
fn a_ball_falls_rests_and_is_drawn_by_placements_alone() {
    let (at, per_frame, commits) = play("rest", None);
    // It came to rest on the slab, where it was dropped.
    assert!((at.y - 0.5).abs() < 0.02, "ball rests at y = {}", at.y);
    assert!(at.x.abs() < 1e-3 && at.z.abs() < 1e-3, "nothing pushed it: {at:?}");
    // Every frame that sent anything sent the ball alone, in the same few
    // bytes: one placement record and one commit.
    let (placements, bytes) = per_frame[0];
    assert_eq!(placements, 1);
    assert!(bytes > 0 && bytes < 200, "a move costs {bytes} bytes");
    assert!(per_frame.iter().all(|f| *f == (placements, bytes)), "{per_frame:?}");
    // Once it lay still it was put to sleep, and still frames sent nothing.
    assert!(commits < 181, "a ball at rest is not sent again: {commits} commits in 180 frames");
    assert!(commits > 31);
}

#[test]
fn held_input_moves_the_ball_and_no_input_does_not() {
    let (pushed, ..) = play("pushed", Some(Button::RIGHT));
    let (other, ..) = play("pushed-left", Some(Button::LEFT));
    assert!(pushed.x > 1.0, "holding right moved the ball to x = {}", pushed.x);
    assert!((pushed.x + other.x).abs() < 1e-3, "left mirrors right: {} and {}", pushed.x, other.x);
    assert!(pushed.z.abs() < 1e-3);
}

#[test]
fn a_level_naming_an_asset_the_title_lacks_is_refused() {
    let store = Store::new("lacking");
    let (scene, _frames) = worker(&store);
    match Game::open(scene, &level([9; 32]), Clock::Stepped) {
        Err(ludus_scene::Error::Refused(_)) => {}
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a level whose geometry is not in the store opened"),
    }
}

#[test]
fn a_lost_worker_ends_the_game_with_an_error() {
    let store = Store::new("lost");
    let geometry = store.put(&cube());
    let (ours, theirs) = UnixStream::pair().unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let served = std::thread::spawn(move || {
        let (vertex, fragment, shadow) = (spirv("scene.vert"), spirv("scene.frag"), spirv("shadow.vert"));
        let device = Vulkan::new(64, 36).expect("a Vulkan adapter");
        let shaders = Shaders { scene_vertex: &vertex, scene_fragment: &fragment, shadow_vertex: &shadow };
        let mut renderer = Renderer::new(device, &shaders, 256).unwrap();
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 20, assets: Some(assets) };
        // A worker that serves one owner and is then cut off.
        let _ = serve(theirs, config, &mut renderer, |_, _| Ok(()));
    });
    let scene = Scene::connect(ours).unwrap();
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    game.frame().unwrap();
    // Cut the channel from the game's side of the pair by shutting it.
    game.app.world_mut().resource_mut::<Link>().scene().shutdown();
    let mut failed = None;
    for frame in 0..5 {
        if let Err(e) = game.frame() {
            failed = Some((frame, e));
            break;
        }
    }
    let (frame, why) = failed.expect("a game whose scene is gone reports it");
    assert_eq!(frame, 0, "{why}");
    assert!(game.frame().is_err(), "and keeps reporting it");
    served.join().unwrap();
}
