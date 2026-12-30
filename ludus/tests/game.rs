//! The runtime against a real worker in this process: a level built from a
//! hand-written index, simulated, and drawn through the scene API. Needs
//! `sh ludus-render/shaders/build.sh` and a Vulkan adapter.

use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::Duration;

use fresco_3d::{cook_geometry, cook_skinned_geometry, Assets};
use ludus::prelude::*;
use ludus::{Index, Link};
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::Renderer;
use ludus_scene::index::{self, Camera, Material, Model, Shape, Sun};
use ludus_scene::Scene;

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
        skin: None,
    };
    Index {
        environment: [0.3, 0.35, 0.4],
        camera: Some(Camera { origin: [0., 3., 12.], rotation: [0., 0., 0., 1.], field_of_view: 0.7, aspect: 16. / 9. }),
        sun: Some(Sun { direction: [0.3, 0.9, 0.3162], irradiance: [3.; 3] }),
        geometries: vec![geometry],
        textures: vec![],
        skins: vec![],
        clips: vec![],
        looks: vec![],
        finishes: vec![],
        lights: vec![],
        settings: vec![],
        morphs: Default::default(),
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
        let files = ludus_render::ShaderFiles::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders")))
            .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
        let device = Vulkan::new(320, 180).expect("a Vulkan adapter");
        let shaders = files.shaders();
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

/// The worker's counts once it has drawn the version committed last: a
/// commit does not wait for its frame, so asked at once the counts may
/// be those of the version before.
fn drawn(game: &mut Game) -> ludus_scene::Stats {
    let asked = std::time::Instant::now();
    loop {
        let commits = game.link().commits;
        let stats = game.link_mut().scene().stats().unwrap();
        if stats.shown == commits {
            return stats;
        }
        assert!(asked.elapsed() < Duration::from_secs(60), "version {commits} was never drawn: {stats:?}");
        std::thread::sleep(Duration::from_millis(2));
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
    // the device, once: 8 vertices at 32 bytes, 36 indices.
    let after_open = drawn(&mut game);
    assert_eq!(after_open.device_bytes, 8 * 32 + 36 * 4);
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
    let stats = drawn(&mut game);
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

/// Where a point of the world is in a picture of `width` by `height`.
fn seen_at(game: &Game, world: Vec3, width: f32, height: f32) -> Vec2 {
    let view = game.app.world().resource::<View>();
    let at = view.rotation.inverse() * (world - view.origin);
    let half = (view.field_of_view / 2.0).tan() * -at.z;
    Vec2::new((at.x / (half * view.aspect) + 1.0) * 0.5 * width, (1.0 - at.y / half) * 0.5 * height)
}

#[test]
fn a_pick_finds_the_entity_a_level_put_there_and_the_row_of_a_batch() {
    let store = Store::new("pick");
    let geometry = store.put(&cube());
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    // A worker with no window has no input to tell of, and a game that
    // asks plays on.
    assert_eq!(game.listen().unwrap(), None);
    game.hear().unwrap();
    let marker = game.named("marker").unwrap();
    let places = [Vec3::new(2.0, 4.0, 0.0), Vec3::new(3.0, 4.0, 0.0), Vec3::new(4.0, 4.0, 0.0)];
    let rows: Vec<_> =
        places.iter().map(|at| (Transform::from_translation(*at).with_scale(Vec3::splat(0.2)), [255; 3])).collect();
    let rows = game.batch(marker, &rows, None).unwrap();
    game.frame().unwrap();
    let mut found = |world: Vec3| {
        let at = seen_at(&game, world, 320.0, 180.0);
        game.pick(at).unwrap().map(|(entity, _)| entity)
    };
    assert_eq!(found(Vec3::new(-4.0, 1.0, 0.0)), Some(marker));
    assert_eq!(places.map(&mut found), [Some(rows[0]), Some(rows[1]), Some(rows[2])]);
    assert_eq!(found(Vec3::new(2.5, 4.0, 0.0)), None);
    // An entity that has moved is found where it is.
    let ball = game.named("ball").unwrap();
    for _ in 0..60 {
        game.frame().unwrap();
    }
    let at = game.transform(ball).unwrap().translation;
    assert!(at.y < 2.0, "the ball fell to {at}");
    let centre = seen_at(&game, at, 320.0, 180.0);
    assert_eq!(game.pick(centre).unwrap().map(|(entity, _)| entity), Some(ball));
    let was = seen_at(&game, Vec3::new(0.0, 3.0, 0.0), 320.0, 180.0);
    assert_eq!(game.pick(was).unwrap(), None);
    assert!(game.pick(Vec2::new(-1.0, 0.0)).is_err(), "a point outside the picture");
    // So many picks a frame and no more, until the next.
    game.frame().unwrap();
    for _ in 0..ludus::MAX_PICKS {
        game.pick(centre).unwrap();
    }
    assert!(game.pick(centre).is_err());
    game.frame().unwrap();
    assert!(game.pick(centre).is_ok());
    game.quit().unwrap();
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

/// The worker has shown the level, with what was added to it since it was
/// opened, before the game's first step runs.
#[test]
fn no_step_runs_before_the_level_is_on_show() {
    #[derive(Resource, Default)]
    struct Shown(Vec<(u64, u64)>);
    let store = Store::new("settled");
    let geometry = store.put(&cube());
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let marker = game.named("marker").unwrap();
    game.batch(marker, &[(Transform::from_xyz(3., 1., 0.), [255; 3])], None).unwrap();
    game.app.init_resource::<Shown>();
    game.app.add_systems(FixedUpdate, |mut link: ResMut<ludus::Link>, mut seen: ResMut<Shown>| {
        let commits = link.commits;
        let shown = link.scene().frames().1;
        seen.0.push((commits, shown));
    });
    game.frame().unwrap();
    game.frame().unwrap();
    let seen = &game.app.world().resource::<Shown>().0;
    // The level, then the batch: two versions, both before the first step.
    assert_eq!((seen.len(), seen[0]), (2, (2, 2)));
    // Asked again with nothing staged, it sends no version and waits for none.
    let commits = game.link().commits;
    game.settle().unwrap();
    assert_eq!((game.link().commits, game.link_mut().scene().frames().1), (commits, commits));
}

/// The steps that found the button down.
#[derive(Resource, Default)]
struct Downs(u32);

#[test]
fn a_press_too_quick_for_any_step_is_met_by_one_and_only_one() {
    let store = Store::new("tap");
    let geometry = store.put(&cube());
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    game.app.init_resource::<Downs>();
    // In no set, so that it may run last of all.
    game.app.add_systems(FixedUpdate, |input: Res<Input>, mut downs: ResMut<Downs>| downs.0 += u32::from(input.held(Button::ACTION)));
    game.settle().unwrap();
    let downs = |game: &mut Game, frames: usize| {
        for _ in 0..frames {
            game.frame().unwrap();
        }
        std::mem::take(&mut game.app.world_mut().resource_mut::<Downs>().0)
    };
    assert_eq!(downs(&mut game, 2), 0);
    game.input().press(Button::ACTION);
    game.input().release(Button::ACTION);
    assert_eq!(downs(&mut game, 3), 1);
    // One that is held is down in each step until it is let go.
    game.input().press(Button::ACTION);
    assert_eq!(downs(&mut game, 3), 3);
    game.input().release(Button::ACTION);
    assert_eq!(downs(&mut game, 3), 0);
    game.quit().unwrap();
}

#[test]
fn a_game_that_stands_still_draws_on_and_makes_up_for_none_of_it() {
    let store = Store::new("still");
    let index = level(store.put(&cube()));
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &index, Clock::Wall).unwrap();
    // A quarter of a second of frames: the game's time in them, and the
    // wall's.
    let mut run = |still: bool| {
        game.stand_still(still);
        let time = |game: &Game| game.app.world().resource::<Time<Fixed>>().elapsed_secs();
        let (was, start) = (time(&game), std::time::Instant::now());
        for _ in 0..15 {
            std::thread::sleep(Duration::from_millis(16));
            game.frame().unwrap();
        }
        (time(&game) - was, start.elapsed().as_secs_f32())
    };
    assert!(run(false).0 > 0.1);
    for _ in 0..3 {
        assert_eq!(run(true).0, 0.0);
    }
    let (time, wall) = run(false);
    assert!(time > 0.1 && time < wall + 0.05, "{time} s of the game in {wall} s");
}

#[test]
fn a_lost_worker_ends_the_game_with_an_error() {
    let store = Store::new("lost");
    let geometry = store.put(&cube());
    let (ours, theirs) = UnixStream::pair().unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let served = std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders")))
            .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
        let device = Vulkan::new(64, 36).expect("a Vulkan adapter");
        let shaders = files.shaders();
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

/// The ordinary way a game gets its scene, with a real limend and a real
/// `ludus-worker` process, and stand-ins for the compositor and for
/// portcullisd: the game asks limend for the `scene` role, the worker takes
/// its compositor connection from limend and its assets from the game, its
/// window is bound into the game's, and the frames reach that window.
mod through_limend {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};

    use limen::catalogue::SlotKind;
    use limen::daemon::{serve as limend, Compositor, Launcher, Shared};
    use limen::proto::{EmbedId, ParentEvent, WindowToken};

    const GAME_UID: u32 = 2000;
    const WORKER_UID: u32 = 65011;
    const GAME_WINDOW: WindowToken = [1; 16];
    const WORKER_WINDOW: WindowToken = [9; 16];
    const EXTENT: (u32, u32) = (96, 54);

    #[derive(Default)]
    struct Seen {
        binds: Vec<(WindowToken, WindowToken, Option<[f32; 4]>)>,
        /// Whole frames the worker's window was given, and their size.
        frames: u64,
        texture: Option<(u32, u32)>,
        workers: Vec<Child>,
        /// What the player does next over the worker's window.
        play: Vec<(u16, Vec<u8>)>,
    }

    /// The compositor's end of a worker's connection: one window that
    /// waits to be embedded, and a count of the frames drawn into it.
    fn window_for(server: UnixStream, seen: Arc<Mutex<Seen>>) {
        use aqueduct::{flag, CLASS_DISPLAY};
        use fresco_protocol::{
            control::*, decode, encode as wire, DisplayInfoResponse, EmbedTokenEvent, SlotKind, SlotReleasedEvent,
            SlotSetPayload, SlotSetShmPayload, WindowCreateReply,
        };
        std::thread::spawn(move || {
            server.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
            let mut c = aqueduct::Connection::wrap(server).unwrap();
            loop {
                let played = std::mem::take(&mut seen.lock().unwrap().play);
                for (op, payload) in played {
                    c.send_message(CLASS_DISPLAY, op, flag::ASYNC_EVENT, &payload).unwrap();
                }
                let m = match c.recv_message() {
                    Ok(m) => m,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                    Err(_) => return,
                };
                match m.op {
                    OP_WINDOW_CREATE => {
                        let reply = wire(&WindowCreateReply { window_id: 23, scale_milli: 1000 }).unwrap();
                        c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply).unwrap();
                        let token = wire(&EmbedTokenEvent { window_id: 23, token: WORKER_WINDOW }).unwrap();
                        c.send_message(CLASS_DISPLAY, EV_WINDOW_EMBED_TOKEN, flag::ASYNC_EVENT, &token).unwrap();
                    }
                    OP_SLOT_SET => {
                        let slot: SlotSetPayload = decode(&m.payload).unwrap();
                        let SlotKind::Texture(desc) = slot.kind;
                        let mut seen = seen.lock().unwrap();
                        seen.texture = Some((desc.width, desc.height));
                        seen.frames += 1;
                    }
                    // Shared memory: read, counted and given back.
                    OP_SLOT_SET_SHM => {
                        let p: SlotSetShmPayload = decode(&m.payload).unwrap();
                        let SlotKind::Texture(desc) = p.kind;
                        let frame = std::fs::File::from(c.take_fds(1).unwrap().remove(0));
                        assert_eq!(frame.metadata().unwrap().len(), p.byte_len);
                        {
                            let mut seen = seen.lock().unwrap();
                            seen.texture = Some((desc.width, desc.height));
                            seen.frames += 1;
                        }
                        let back = SlotReleasedEvent { window_id: 23, slot_id: p.slot_id, buffer_index: p.buffer_index, seq: p.seq };
                        // The worker may have ended since.
                        let _ = c.send_message(CLASS_DISPLAY, EV_SLOT_RELEASED, flag::ASYNC_EVENT, &wire(&back).unwrap());
                    }
                    OP_SLOT_UPDATE_REGION => seen.lock().unwrap().frames += 1,
                    OP_DISPLAY_INFO => {
                        let info = wire(&DisplayInfoResponse {
                            width: 800,
                            height: 600,
                            reserved_top: 24,
                            refresh_mhz: 60000,
                            scale_milli: 1000,
                        })
                        .unwrap();
                        c.send_message(CLASS_DISPLAY, OP_DISPLAY_INFO, flag::IS_RESPONSE, &info).unwrap();
                    }
                    _ => (),
                }
            }
        });
    }

    struct Fresco(Arc<Mutex<Seen>>);
    impl Compositor for Fresco {
        fn bind(&mut self, p: WindowToken, c: WindowToken, kind: SlotKind, rect: Option<[f32; 4]>, _z: u8) -> Result<(u32, u32), u8> {
            assert_eq!(kind, SlotKind::Under);
            self.0.lock().unwrap().binds.push((p, c, rect));
            if (p, c) == (GAME_WINDOW, WORKER_WINDOW) { Ok((GAME_UID, WORKER_UID)) } else { Err(2) }
        }
        fn embed_connection(&mut self, owner: u32) -> Result<UnixStream, u8> {
            assert_eq!(owner, WORKER_UID, "the connection is made for the worker's uid");
            let (theirs, ours) = UnixStream::pair().unwrap();
            window_for(ours, self.0.clone());
            Ok(theirs)
        }
    }

    /// portcullisd: starts the worker with limend's channel as its standard
    /// input and the scene channel as its standard output, as the real
    /// launch lane does in a jail.
    struct Launch(Arc<Mutex<Seen>>);
    impl Launcher for Launch {
        fn launch(&mut self, app: &str, _: EmbedId, _: UnixStream) -> Result<u32, String> {
            Err(format!("nothing starts {app} here"))
        }
        fn launch_scene(&mut self, _: EmbedId, channel: UnixStream, parent: u32, wire: UnixStream) -> Result<u32, String> {
            assert_eq!(parent, GAME_UID);
            let root = env!("CARGO_MANIFEST_DIR");
            let worker = std::env::var("LUDUS_WORKER")
                .unwrap_or_else(|_| format!("{root}/../ludus-render/target/release/ludus-worker"));
            let child = Command::new(&worker)
                .args(["--supervised", "stdout", "--shadow-side", "1024", "--shaders"])
                .arg(format!("{root}/../ludus-render/shaders"))
                .env_remove("LIMEN_FD")
                .stdin(Stdio::from(std::os::fd::OwnedFd::from(channel)))
                .stdout(Stdio::from(std::os::fd::OwnedFd::from(wire)))
                .spawn()
                .map_err(|e| format!("{worker}: {e}; build ludus-render first"))?;
            self.0.lock().unwrap().workers.push(child);
            Ok(WORKER_UID)
        }
        fn end(&mut self, _: EmbedId) {}
    }

    #[test]
    fn a_game_gets_its_scene_from_limend_and_its_frames_reach_the_bound_window() {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let shared = Shared::new(
            Box::new(Fresco(seen.clone())),
            Box::new(Launch(seen.clone())),
            Box::new(|uid| (uid == GAME_UID).then(|| ("ana".to_string(), "org.atrium.ludus.yard".to_string()))),
            Box::new(|_, _| None),
        );
        let (ours, theirs) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let _ = limend(aqueduct::Connection::wrap(theirs).unwrap(), GAME_UID, shared);
        });
        let mut parent = limen::client::Parent::wrap(aqueduct::Connection::wrap(ours).unwrap());

        let store = Store::new("limend");
        let cube = cube();
        let geometry = store.put(&cube);
        let granted = ludus::system::scene(
            &mut parent,
            &ludus::system::Ask { window: GAME_WINDOW, assets: Some(&store.0), extent: EXTENT, scene_limit: usize::MAX, under: true, z: 0 },
        )
        .unwrap();
        assert!(!granted.adapter.is_empty());
        // The worker capped what the game asked to hold.
        assert_eq!(granted.scene.limits().scene_bytes, 256 << 20);
        parent.place(granted.embed, Some([16.0, 40.0, 96.0, 54.0])).unwrap();

        let mut game = Game::open(granted.scene, &level(geometry), Clock::Stepped).unwrap();
        // The geometry came from the directory the game passed.
        assert_eq!(drawn(&mut game).device_bytes, 8 * 32 + 36 * 4);
        for _ in 0..20 {
            game.frame().unwrap();
        }
        // A click over the scene reaches the game through the worker, in the
        // picture's pixels, and the game learns what was clicked.
        assert_eq!(game.listen().unwrap(), Some(EXTENT));
        let at = seen_at(&game, Vec3::new(-4.0, 1.0, 0.0), 96.0, 54.0);
        {
            use fresco_protocol::{control, encode, InputKeyEvent, InputPointerButtonEvent};
            let button = |pressed| InputPointerButtonEvent {
                window_id: 23, x: at.x, y: at.y, button: 1, pressed, modifiers: 0, activation: [5; 16],
            };
            let key = InputKeyEvent {
                window_id: 23, hid_usage: 0x4f, pressed: true, modifiers: 0, activation: [5; 16], repeat: false,
            };
            seen.lock().unwrap().play = vec![
                (control::EV_INPUT_POINTER_BUTTON, encode(&button(true)).unwrap()),
                (control::EV_INPUT_KEY, encode(&key).unwrap()),
            ];
        }
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let mut told = Vec::new();
        while told.len() < 2 {
            assert!(std::time::Instant::now() < until, "the click never came: {told:?}");
            game.hear().unwrap();
            told.extend_from_slice(game.input().happened());
            game.frame().unwrap();
        }
        assert_eq!(told, [
            ludus_scene::Input::Button { x: at.x, y: at.y, button: 1, pressed: true, modifiers: 0 },
            ludus_scene::Input::Key { usage: 0x4f, pressed: true, repeat: false, modifiers: 0 },
        ]);
        assert_eq!((game.input().pointer(), game.input().pointer_held(1)), (Some(at), true));
        let marker = game.named("marker").unwrap();
        assert_eq!(game.pick(at).unwrap().map(|(entity, _)| entity), Some(marker));

        let commits = game.link().commits;
        let (presented, shown) = game.quit().unwrap();
        assert_eq!(shown, commits);
        assert!(presented >= 1 && presented <= commits);

        // limend bound the worker's window under the game's, as it was asked to.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        let mut attached = false;
        while !attached && std::time::Instant::now() < until {
            attached = matches!(
                parent.poll(Duration::from_millis(100)).unwrap(),
                Some(ParentEvent::Attached { embed }) if embed == granted.embed
            );
        }
        assert!(attached, "the game was told its scene is attached");
        // The last frames may still be on their way to the window.
        while seen.lock().unwrap().frames < presented && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut worker = {
            let mut seen = seen.lock().unwrap();
            assert_eq!(seen.binds.first().map(|b| (b.0, b.1)), Some((GAME_WINDOW, WORKER_WINDOW)));
            assert_eq!(seen.texture, Some(EXTENT));
            assert_eq!(seen.frames, presented, "every presented frame went to the worker's window");
            seen.workers.pop().unwrap()
        };
        // The owner quit, so the worker ends by itself.
        let until = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = worker.try_wait().unwrap() {
                break status;
            }
            assert!(std::time::Instant::now() < until, "the worker outlived its game");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(status.success(), "the worker ended with {status}");
    }
}

/// A worker as [`worker`] makes one, which also hands back what its last
/// frame saw at each pixel.
fn watched(store: &Store) -> (Scene, mpsc::Receiver<Vec<Option<u32>>>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders")))
            .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
        let device = Vulkan::new(320, 180).expect("a Vulkan adapter");
        let mut renderer = Renderer::new(device, &files.shaders(), 1024).unwrap();
        let mut last = Vec::new();
        let config = Config { token: [7; 16], generation: 1, grant: 4 << 20, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, frame| {
            last = frame.visibility.iter().map(|seen| seen.map(|(id, _)| id)).collect();
            Ok(())
        })
        .unwrap();
        tx.send(last).unwrap();
    });
    (Scene::connect(ours).unwrap(), rx)
}

/// Where crate `i` of a square of `side` by `side` stands on the slab.
fn stood(i: u32, side: u32) -> Transform {
    let step = 16.0 / side as f32;
    let at = |n: u32| -8.0 + step * (n as f32 + 0.5);
    Transform {
        translation: Vec3::new(at(i % side), step * 0.3, at(i / side)),
        rotation: Quat::from_rotation_y(i as f32 * 0.37),
        scale: Vec3::splat(step * 0.3),
    }
}

#[test]
fn ten_thousand_crates_go_as_one_batch_and_a_moved_one_costs_one_row() {
    let store = Store::new("crates");
    let geometry = store.put(&cube());
    let (scene, last) = watched(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let marker = game.named("marker").unwrap();
    let before = drawn(&mut game);

    let rows: Vec<_> = (0..10_000u32).map(|i| (stood(i, 100), [200, (i % 256) as u8, 90])).collect();
    let sent = game.link().sent_bytes();
    let crates = game.batch(marker, &rows, None).unwrap();
    assert_eq!(crates.len(), 10_000);
    game.frame().unwrap();
    // 52 bytes a crate, and the records' headers: under 3% more.
    let cost = game.link().sent_bytes() - sent;
    assert!((520_000..536_000).contains(&cost), "ten thousand crates cost {cost} bytes on the wire");
    let held = drawn(&mut game);
    assert_eq!(held.device_bytes, before.device_bytes + 520_000, "the crates' mesh was on the device already");

    // A frame in which no crate moves sends no row (the level's ball is
    // falling, and goes as its own placement); one crate lifted sends its
    // row.
    game.frame().unwrap();
    assert_eq!(game.link().rows, 0);
    let still = game.link().last_bytes;
    game.place(crates[5_050], Vec3::new(0.0, 2.0, 0.0));
    game.frame().unwrap();
    assert_eq!(game.link().rows, 1);
    let bytes = game.link().last_bytes - still;
    assert!((52..52 + 40).contains(&bytes), "one moved crate costs {bytes} bytes");
    let after = drawn(&mut game);
    assert_eq!(after.device_bytes, held.device_bytes + 52);

    // Neighbours go together, others apart; a tint is an edit like a move.
    for at in [10usize, 11, 12, 9_000] {
        let mut row = game.app.world_mut().get_mut::<Row>(crates[at]).unwrap();
        row.tint = [10, 250, 10];
    }
    game.frame().unwrap();
    assert_eq!(game.link().rows, 5);
    let bytes = game.link().last_bytes - still;
    assert!((4 * 52..4 * 52 + 80).contains(&bytes), "three neighbours and one apart cost {bytes} bytes");

    // The lifted crate is seen: it is placement 3 + 5050, after the level's
    // three models.
    game.quit().unwrap();
    let seen = last.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(seen.iter().flatten().any(|id| *id == 3 + 5_050), "the lifted crate is not in the last frame");
    let kinds = seen.iter().flatten().filter(|id| **id >= 3).collect::<std::collections::BTreeSet<_>>().len();
    assert!(kinds > 2_000, "only {kinds} crates are in view");
}

#[test]
fn a_batch_of_crates_is_the_picture_of_as_many_models() {
    let store = Store::new("alike");
    let geometry = store.put(&cube());
    let count = 200u32;

    let (scene, as_batch) = watched(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let marker = game.named("marker").unwrap();
    let rows: Vec<_> = (0..count).map(|i| (stood(i, 14), [255; 3])).collect();
    game.batch(marker, &rows[..196], None).unwrap();
    game.frame().unwrap();
    game.quit().unwrap();
    let as_batch = as_batch.recv_timeout(Duration::from_secs(60)).unwrap();

    let mut apart = level(geometry);
    for (at, _) in &rows[..196] {
        apart.models.push(Model {
            name: String::new(),
            geometry: 0,
            material: 0,
            translation: at.translation.to_array(),
            rotation: at.rotation.to_array(),
            scale: at.scale.to_array(),
            body: index::Body::None,
            shape: Shape::None,
            skin: None,
        });
    }
    let (scene, as_models) = watched(&store);
    let game = Game::open(scene, &apart, Clock::Stepped).unwrap();
    game.quit().unwrap();
    let as_models = as_models.recv_timeout(Duration::from_secs(60)).unwrap();

    assert_eq!(as_batch.len(), as_models.len());
    let crates = as_models.iter().flatten().filter(|id| **id >= 3).collect::<std::collections::BTreeSet<_>>().len();
    assert!(crates > 150, "only {crates} of the models are in view");
    let differ = as_batch.iter().zip(&as_models).filter(|(a, b)| a != b).count();
    assert!(differ * 5_000 <= as_batch.len(), "{differ} pixels see another crate");
}

/// An arm along x from the origin, 2.4 m long and 0.3 m thick at y = 1,
/// in rings a tenth of a metre apart: positions, triangles, and a skin of
/// three joints (upper, lower from the elbow at x = 1.2, hand from 2.0).
fn arm() -> (Vec<[f32; 3]>, Vec<[u32; 3]>, Vec<[u8; 8]>) {
    let (mut positions, mut triangles, mut skin) = (Vec::new(), Vec::new(), Vec::new());
    for ring in 0..=24u32 {
        let x = 2.4 * ring as f32 / 24.0;
        let hand = (255.0 * ((x - 1.9) / 0.2).clamp(0., 1.)).round() as u8;
        let fore = (f32::from(255 - hand) * ((x - 0.9) / 0.6).clamp(0., 1.)).round() as u8;
        for (y, z) in [(-0.15, -0.15), (0.15, -0.15), (0.15, 0.15), (-0.15, 0.15)] {
            positions.push([x, 1.0 + y, z]);
            skin.push([0, 1, 2, 0, 255 - hand - fore, fore, hand, 0]);
        }
        if ring > 0 {
            let (a, b) = ((ring - 1) * 4, ring * 4);
            for side in 0..4 {
                let next = (side + 1) % 4;
                triangles.extend([[a + side, a + next, b + next], [a + side, b + next, b + side]]);
            }
        }
    }
    triangles.extend([[0, 2, 1], [0, 3, 2], [96, 97, 98], [96, 98, 99]]);
    (positions, triangles, skin)
}

/// A level of one model of `geometry`, under the arm's skin or under none.
fn arm_level(geometry: [u8; 32], skinned: bool) -> Index {
    let joint = |name: &str, parent, x: f32, rests: f32| index::Joint {
        name: name.into(),
        parent,
        translation: [x, if parent.is_none() { 1. } else { 0. }, 0.],
        rotation: [0., 0., 0., 1.],
        scale: [1.; 3],
        inverse_bind: [[1., 0., 0., -rests], [0., 1., 0., -1.], [0., 0., 1., 0.]],
    };
    Index {
        environment: [0.3, 0.35, 0.4],
        camera: Some(Camera { origin: [1.2, 1.6, 6.], rotation: [0., 0., 0., 1.], field_of_view: 0.7, aspect: 16. / 9. }),
        sun: Some(Sun { direction: [0.3, 0.9, 0.3162], irradiance: [3.; 3] }),
        geometries: vec![geometry],
        textures: vec![],
        materials: vec![Material { base_colour: [0.8, 0.5, 0.3], texture: None }],
        skins: if skinned {
            vec![index::Skin {
                joints: vec![joint("upper", None, 0., 0.), joint("lower", Some(0), 1.2, 1.2), joint("hand", Some(1), 0.8, 2.0)],
            }]
        } else {
            vec![]
        },
        clips: vec![],
        looks: vec![],
        finishes: vec![],
        lights: vec![],
        settings: vec![],
        morphs: Default::default(),
        models: vec![Model {
            name: "arm".into(),
            geometry: 0,
            material: 0,
            translation: [0.; 3],
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
            body: index::Body::None,
            shape: Shape::None,
            skin: skinned.then_some(0),
        }],
    }
}

#[test]
fn a_rig_posed_by_the_game_is_the_mesh_bent_by_hand_and_costs_its_joints() {
    let store = Store::new("rig");
    let (positions, triangles, skin) = arm();
    let skinned = store.put(&cook_skinned_geometry(&positions, &triangles, None, None, Some(&skin)).unwrap());

    let (scene, drawn) = watched(&store);
    let mut game = Game::open(scene, &arm_level(skinned, true), Clock::Stepped).unwrap();
    let arm = game.named("arm").unwrap();
    game.frame().unwrap();
    let (commits, bytes) = (game.link().commits, game.link().sent_bytes());
    // Nothing moved: nothing is sent, however many frames pass.
    game.frame().unwrap();
    assert_eq!((game.link().commits, game.link().sent_bytes(), game.link().joints), (commits, bytes, 0));

    // The elbow turned a right angle: the two joints from it on are sent,
    // as one edit, and the shoulder's is not.
    let elbow = game.app.world().get::<Rig>(arm).unwrap().joint("lower").unwrap();
    assert_eq!(elbow, 1);
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints[elbow].rotation = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
    game.frame().unwrap();
    assert_eq!((game.link().joints, game.link().last_placements), (2, 0));
    let edit = game.link().last_bytes;
    assert!((2 * 48..2 * 48 + 96).contains(&edit), "two joints cost {edit} bytes");
    // The hand turned on its own: one joint. The same turn set again: none.
    let turn = Quat::from_rotation_x(0.6);
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints[2].rotation = turn;
    game.frame().unwrap();
    assert_eq!(game.link().joints, 3);
    let commits = game.link().commits;
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints[2].rotation = turn;
    game.frame().unwrap();
    assert_eq!((game.link().joints, game.link().commits), (3, commits));
    // Scales that are each in range and multiply out of it down the
    // chain, and a joint that is no number: the worker would refuse either
    // and end the scene, so neither is sent. The arm rests (three joints
    // go back), the game goes on, and the pose is taken again once it fits.
    let was = game.app.world().get::<Rig>(arm).unwrap().joints.clone();
    for bad in [1e4, f32::NAN] {
        let mut rig = game.app.world_mut().get_mut::<Rig>(arm).unwrap();
        rig.joints[0].scale = Vec3::splat(bad);
        rig.joints[1].scale = Vec3::splat(bad);
        game.frame().unwrap();
        game.frame().unwrap();
    }
    assert_eq!(game.link().joints, 3 + 2);
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints = was;
    game.frame().unwrap();
    assert_eq!(game.link().joints, 3 + 2 + 2);
    let (joints, commits) = (game.link().joints, game.link().commits);
    // Put back, and the whole arm lifted: its placement goes, and the one
    // joint that moved in the mesh.
    let rest = game.app.world().get::<Rig>(arm).unwrap().rest(2).unwrap();
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints[2] = rest;
    game.app.world_mut().get_mut::<Transform>(arm).unwrap().translation.y = 0.5;
    game.frame().unwrap();
    assert_eq!((game.link().joints - joints, game.link().commits - commits, game.link().last_placements), (1, 1, 1));
    game.quit().unwrap();
    let drawn = drawn.recv_timeout(Duration::from_secs(60)).unwrap();

    // The same arm bent here, by the published rule, and drawn as a plain
    // model: about the elbow at (1.2, 1), a quarter turn takes (x, y) to
    // (1.2 - (y - 1), 1 + (x - 1.2)).
    let bent = |lift: f32, turned: bool| -> Vec<[f32; 3]> {
        positions
            .iter()
            .zip(&skin)
            .map(|(p, held)| {
                let moved = if turned { [1.2 - (p[1] - 1.0), 1.0 + (p[0] - 1.2), p[2]] } else { *p };
                let stays = f32::from(held[4]) / 255.0;
                [p[0] * stays + moved[0] * (1.0 - stays), p[1] * stays + moved[1] * (1.0 - stays) + lift, p[2]]
            })
            .collect()
    };
    let picture = |positions: &[[f32; 3]]| {
        let plain = store.put(&cook_geometry(positions, &triangles, None, None).unwrap());
        let (scene, seen) = watched(&store);
        Game::open(scene, &arm_level(plain, false), Clock::Stepped).unwrap().quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let by_hand = picture(&bent(0.5, true));
    assert_eq!(drawn.len(), by_hand.len());
    let seen = by_hand.iter().flatten().count();
    assert!(seen > 1000, "only {seen} pixels of the arm are in view");
    let differ = drawn.iter().zip(&by_hand).filter(|(a, b)| a != b).count();
    println!("a rig against the arm bent by hand: {seen} px of arm, {differ} differ");
    assert!(differ * 2_000 <= drawn.len(), "{differ} pixels differ from the arm bent by hand");
    // The comparison does notice an arm left straight.
    let straight = picture(&bent(0.5, false));
    let stale = drawn.iter().zip(&straight).filter(|(a, b)| a != b).count();
    println!("the same against the arm left straight: {stale} differ");
    assert!(stale > 500, "an arm left straight went unnoticed ({stale})");
}

#[test]
fn a_pick_finds_a_rig_where_its_pose_puts_it() {
    let store = Store::new("pick-rig");
    let (positions, triangles, skin) = arm();
    let geometry = store.put(&cook_skinned_geometry(&positions, &triangles, None, None, Some(&skin)).unwrap());
    let (scene, seen) = watched(&store);
    let mut game = Game::open(scene, &arm_level(geometry, true), Clock::Stepped).unwrap();
    let rig = game.app.world_mut().query_filtered::<Entity, With<Rig>>().single(game.app.world()).unwrap();
    game.app.world_mut().get_mut::<Rig>(rig).unwrap().joints[1].rotation = Quat::from_rotation_z(1.2);
    game.frame().unwrap();
    let picks: Vec<bool> = (0..180u16)
        .step_by(6)
        .flat_map(|y| (0..320u16).step_by(4).map(move |x| Vec2::new(f32::from(x) + 0.5, f32::from(y) + 0.5)))
        .enumerate()
        .map(|(i, at)| {
            if i % 16 == 0 {
                game.frame().unwrap();
            }
            game.pick(at).unwrap().is_some_and(|(entity, _)| entity == rig)
        })
        .collect();
    game.quit().unwrap();
    // The worker's own picture of it, at the same pixels.
    let drawn = seen.recv_timeout(Duration::from_secs(60)).unwrap();
    let drawn: Vec<bool> =
        (0..180).step_by(6).flat_map(|y| (0..320).step_by(4).map(move |x| y * 320 + x)).map(|at| drawn[at].is_some()).collect();
    let on = drawn.iter().filter(|on| **on).count();
    let differ = picks.iter().zip(&drawn).filter(|(a, b)| a != b).count();
    println!("a bent rig: {on} of {} points on it, {differ} picked otherwise than drawn", drawn.len());
    assert!(on > 40 && differ * 20 <= on, "{on} {differ}");
}

#[test]
fn a_morph_weighed_by_the_game_is_the_mesh_changed_by_hand_and_costs_its_weights() {
    use fresco_3d::{cook_targets, Target};
    use ludus::anim::Clips;
    use ludus::{Morph, MorphAnimator};
    use ludus_scene::clip::{Clip, Mode, Path, Track};
    let store = Store::new("morph");
    let (positions, triangles, skin) = arm();
    let skinned = store.put(&cook_skinned_geometry(&positions, &triangles, None, None, Some(&skin)).unwrap());
    // "swell" doubles the arm's thickness about its middle; "droop" lowers
    // the last ring by a metre.
    let swells: Vec<[f32; 3]> = positions.iter().map(|p| [0.0, p[1] - 1.0, p[2]]).collect();
    let count = u32::try_from(positions.len()).unwrap();
    let targets = [
        Target { vertices: (0..count).collect(), positions: swells.clone(), normals: vec![] },
        Target { vertices: (count - 4..count).collect(), positions: vec![[0.0, -1.0, 0.0]; 4], normals: vec![] },
    ];
    let targets = store.put(&cook_targets(count, &targets, false).unwrap());
    // Swell goes from none to one in a second.
    let track = Track { joint: 0, path: Path::Weight, mode: Mode::Linear, times: vec![0.0, 1.0], values: vec![0.0, 1.0] };
    let clip = Clip { joints: 2, duration: 1.0, tracks: vec![track] };
    let mut level = arm_level(skinned, true);
    level.morphs = index::Morphs {
        morphs: vec![index::Morph { geometry: 0, targets, names: vec!["swell".into(), "droop".into()] }],
        standing: vec![(0, vec![0.0, 0.5])],
        clips: vec![index::MorphClip { name: "breathe".into(), morph: 0, hash: store.put(&clip.encode().unwrap()) }],
    };
    let read = |hash: &[u8; 32]| {
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::read(store.0.join(name)).map_err(|e| e.to_string())
    };
    let clips = Clips::load(&level, read).unwrap();
    // A clip for a morph of another size, and one of joints, are refused.
    for (other, says) in [
        (Clip { joints: 3, ..clip.clone() }, "it weighs 3 targets and its morph has 2"),
        (
            Clip {
                tracks: vec![Track { path: Path::Translation, values: vec![0.0; 6], ..clip.tracks[0].clone() }],
                ..clip.clone()
            },
            "it moves joints",
        ),
    ] {
        let mut bad = level.clone();
        bad.morphs.clips[0].hash = store.put(&other.encode().unwrap());
        let why = Clips::load(&bad, read).unwrap_err();
        assert!(why.contains(says), "{why}");
    }

    let (scene, drawn) = watched(&store);
    let mut game = Game::open(scene, &level, Clock::Stepped).unwrap();
    let arm = game.named("arm").unwrap();
    game.frame().unwrap();
    let (commits, bytes) = (game.link().commits, game.link().sent_bytes());
    game.frame().unwrap();
    assert_eq!((game.link().commits, game.link().sent_bytes(), game.link().weights), (commits, bytes, 0));
    let weigh = |game: &mut Game, name: &str, weight: f32| {
        game.app.world_mut().get_mut::<Morph>(arm).unwrap().weigh(name, weight)
    };
    // One weight is one number, however many vertices it moves.
    assert!(weigh(&mut game, "droop", 1.0) && !weigh(&mut game, "wink", 1.0));
    game.frame().unwrap();
    let edit = game.link().last_bytes;
    assert_eq!((game.link().weights, game.link().last_placements), (1, 0));
    assert!((12..96).contains(&edit), "one weight cost {edit} bytes");
    // The same again is nothing; what the worker would refuse is brought
    // to what it takes, and the game goes on.
    weigh(&mut game, "droop", 1.0);
    game.frame().unwrap();
    assert_eq!(game.link().weights, 1);
    weigh(&mut game, "droop", f32::NAN);
    weigh(&mut game, "swell", f32::INFINITY);
    game.frame().unwrap();
    game.frame().unwrap();
    assert_eq!(game.link().weights, 3);
    game.app.world_mut().get_mut::<Morph>(arm).unwrap().weights.clear();
    game.frame().unwrap();
    assert_eq!(game.link().weights, 4);

    // The clip for half a second, with the elbow at an eighth of a turn. A
    // target the clip has no track for goes where the level had it.
    let breathe = clips.of_morph(game.app.world().get::<Morph>(arm).unwrap(), "breathe").unwrap();
    let mut animator = MorphAnimator::default();
    animator.0.play(breathe, false);
    game.app.world_mut().entity_mut(arm).insert(animator);
    let angle = std::f32::consts::FRAC_PI_4;
    game.app.world_mut().get_mut::<Rig>(arm).unwrap().joints[1].rotation = Quat::from_rotation_z(angle);
    for _ in 0..30 {
        game.frame().unwrap();
    }
    let weights = game.app.world().get::<Morph>(arm).unwrap().weights.clone();
    assert!((weights[0] - 0.5).abs() < 1e-5 && weights[1] == 0.5, "{weights:?}");
    // A second of it, far off, has weights of its own.
    let twin = game.twin(arm, Transform::from_xyz(0.0, 500.0, 0.0)).unwrap();
    game.app.world_mut().get_mut::<Morph>(twin).unwrap().weights = vec![-1.0, 0.0];
    game.app.world_mut().entity_mut(arm).remove::<MorphAnimator>();
    game.frame().unwrap();
    // The worker's pick finds the swollen arm where the thin one is not:
    // 0.2 m above the shoulder's middle.
    let view = *game.app.world().resource::<View>();
    let above = view.rotation.inverse() * (Vec3::new(0.3, 1.2, 0.2) - view.origin);
    let half = (view.field_of_view / 2.0).tan();
    let at = Vec2::new(
        160.0 + 160.0 * above.x / (-above.z * half * view.aspect),
        90.0 - 90.0 * above.y / (-above.z * half),
    );
    assert_eq!(game.pick(at).unwrap().map(|(entity, _)| entity), Some(arm));
    game.quit().unwrap();
    let drawn = drawn.recv_timeout(Duration::from_secs(60)).unwrap();

    // The same arm swollen by half and its end lowered here, then bent by
    // `angle` about the elbow at (1.2, 1), and drawn as a plain model.
    let picture = |swell: f32, droop: f32| {
        let (sin, cos) = angle.sin_cos();
        let changed: Vec<[f32; 3]> = positions
            .iter()
            .zip(&skin)
            .enumerate()
            .map(|(i, (p, held))| {
                let fall = if i + 4 >= positions.len() { droop } else { 0.0 };
                let p = [p[0], p[1] + swell * (p[1] - 1.0) - fall, p[2] + swell * p[2]];
                let (x, y) = (p[0] - 1.2, p[1] - 1.0);
                let moved = [1.2 + cos * x - sin * y, 1.0 + sin * x + cos * y];
                let stays = f32::from(held[4]) / 255.0;
                [p[0] * stays + moved[0] * (1.0 - stays), p[1] * stays + moved[1] * (1.0 - stays), p[2]]
            })
            .collect();
        let plain = store.put(&cook_geometry(&changed, &triangles, None, None).unwrap());
        let (scene, seen) = watched(&store);
        Game::open(scene, &arm_level(plain, false), Clock::Stepped).unwrap().quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let by_hand = picture(0.5, 0.5);
    let seen = by_hand.iter().flatten().count();
    assert!(seen > 1000, "only {seen} pixels of the arm are in view");
    let differ = |other: &[Option<u32>]| drawn.iter().zip(other).filter(|(a, b)| a != b).count();
    let (same, thin, straight) = (differ(&by_hand), differ(&picture(0.0, 0.5)), differ(&picture(0.5, 0.0)));
    println!("a morphed arm against one changed by hand: {seen} px, {same} differ; not swollen {thin}, not lowered {straight}");
    assert!(same * 2_000 <= drawn.len(), "{same} pixels differ from the arm changed by hand");
    // The comparison does notice either target left out.
    assert!(thin > 300 && straight > 40, "{thin} {straight}");
}

#[test]
fn a_clip_played_on_a_rig_is_the_mesh_bent_by_hand_at_that_time() {
    use ludus::anim::{Animator, Clips};
    use ludus_scene::clip::{Clip, Mode, Path, Track};
    let store = Store::new("clip");
    let (positions, triangles, skin) = arm();
    let skinned = store.put(&cook_skinned_geometry(&positions, &triangles, None, None, Some(&skin)).unwrap());
    // The elbow turns a quarter about z in a second.
    let half = std::f32::consts::FRAC_1_SQRT_2;
    let turn = |joints| Clip {
        joints,
        duration: 1.0,
        tracks: vec![Track {
            joint: 1,
            path: Path::Rotation,
            mode: Mode::Linear,
            times: vec![0.0, 1.0],
            values: vec![0., 0., 0., 1., 0., 0., half, half],
        }],
    };
    let mut level = arm_level(skinned, true);
    let bend = store.put(&turn(3).encode().unwrap());
    level.clips.push(index::ClipRef { name: "bend".into(), skin: 0, hash: bend });
    let read = |hash: &[u8; 32]| {
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::read(store.0.join(name)).map_err(|e| e.to_string())
    };

    // A clip is taken only as the bytes its name says, for a skin its size.
    let clips = Clips::load(&level, read).unwrap();
    let why = Clips::load(&level, |_| Ok(turn(3).encode().unwrap()[..40].to_vec())).unwrap_err();
    assert!(why.contains("clip bend: its bytes are not the ones its name says"), "{why}");
    let mut other = level.clone();
    other.clips[0].hash = store.put(&turn(2).encode().unwrap());
    let why = Clips::load(&other, read).unwrap_err();
    assert!(why.contains("clip bend: it moves 2 joints and its skin has 3"), "{why}");
    let mut twice = level.clone();
    twice.clips.push(level.clips[0].clone());
    assert!(Clips::load(&twice, read).unwrap_err().contains("two clips of one skin have this name"));
    let mut lost = level.clone();
    lost.clips[0].hash = [0; 32];
    assert!(Clips::load(&lost, read).unwrap_err().starts_with("clip bend: "));

    let (scene, drawn) = watched(&store);
    let mut game = Game::open(scene, &level, Clock::Stepped).unwrap();
    let arm_entity = game.named("arm").unwrap();
    let clip = clips.get(game.app.world().get::<Rig>(arm_entity).unwrap(), "bend").unwrap();
    assert!(clips.get(game.app.world().get::<Rig>(arm_entity).unwrap(), "wave").is_none());
    let mut animator = Animator::default();
    animator.play(clip, false);
    game.app.world_mut().entity_mut(arm_entity).insert(animator);
    // Thirty steps of a sixtieth: half a second, half way between the two
    // keys, which is an eighth of a turn exactly. Each step moved the
    // elbow and the hand in the mesh, and nothing else was sent.
    for _ in 0..30 {
        game.frame().unwrap();
    }
    let time = game.app.world().get::<Animator>(arm_entity).unwrap().layers()[0].time;
    assert!((time - 0.5).abs() < 1e-5, "{time}");
    assert_eq!((game.link().joints, game.link().last_placements), (60, 0));
    let turned = game.app.world().get::<Rig>(arm_entity).unwrap().joints[1].rotation;
    assert!(turned.dot(Quat::from_rotation_z(std::f32::consts::FRAC_PI_4)).abs() > 1.0 - 1e-6, "{turned:?}");
    game.quit().unwrap();
    let drawn = drawn.recv_timeout(Duration::from_secs(60)).unwrap();

    // The same arm bent here by `angle` about the elbow at (1.2, 1), by
    // the published rule, and drawn as a plain model.
    let picture = |angle: f32| {
        let (sin, cos) = angle.sin_cos();
        let bent: Vec<[f32; 3]> = positions
            .iter()
            .zip(&skin)
            .map(|(p, held)| {
                let (x, y) = (p[0] - 1.2, p[1] - 1.0);
                let moved = [1.2 + cos * x - sin * y, 1.0 + sin * x + cos * y];
                let stays = f32::from(held[4]) / 255.0;
                [p[0] * stays + moved[0] * (1.0 - stays), p[1] * stays + moved[1] * (1.0 - stays), p[2]]
            })
            .collect();
        let plain = store.put(&cook_geometry(&bent, &triangles, None, None).unwrap());
        let (scene, seen) = watched(&store);
        Game::open(scene, &arm_level(plain, false), Clock::Stepped).unwrap().quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let by_hand = picture(std::f32::consts::FRAC_PI_4);
    let seen = by_hand.iter().flatten().count();
    assert!(seen > 1000, "only {seen} pixels of the arm are in view");
    let differ = drawn.iter().zip(&by_hand).filter(|(a, b)| a != b).count();
    println!("a clip half a second in against the arm bent an eighth turn by hand: {seen} px of arm, {differ} differ");
    assert!(differ * 2_000 <= drawn.len(), "{differ} pixels differ from the arm bent by hand");
    // The comparison does notice a clip a tenth of a second behind.
    let late = picture(0.4 * std::f32::consts::FRAC_PI_2);
    let stale = drawn.iter().zip(&late).filter(|(a, b)| a != b).count();
    println!("the same against the arm a tenth of a second behind: {stale} differ");
    assert!(stale > 60, "a clip a tenth of a second behind went unnoticed ({stale})");
}

/// A worker as [`worker`] makes one, which also hands back the colour of
/// its last frame.
fn coloured(store: &Store) -> (Scene, mpsc::Receiver<Vec<[f32; 4]>>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let assets = Assets::new(std::fs::File::open(&store.0).unwrap().into());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders")))
            .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
        let device = Vulkan::new(320, 180).expect("a Vulkan adapter");
        let mut renderer = Renderer::new(device, &files.shaders(), 1024).unwrap();
        let mut last = Vec::new();
        let config = Config { token: [7; 16], generation: 1, grant: 4 << 20, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, frame| {
            last = frame.colour.clone();
            Ok(())
        })
        .unwrap();
        tx.send(last).unwrap();
    });
    (Scene::connect(ours).unwrap(), rx)
}

#[test]
fn a_spray_run_by_the_game_is_the_emitter_of_that_age_and_costs_only_its_numbers() {
    let store = Store::new("spray");
    let geometry = store.put(&cube());
    let params = EmitterParams {
        // Not read: the entity's Transform says where and which way.
        origin: [99.0; 3],
        age: 99.0,
        rate: 120.0,
        lifetime: 1.0,
        direction: [0.0, 1.0, 0.0],
        spread: 0.25,
        speed: [3.0, 4.0],
        gravity: [0.0, -6.0, 0.0],
        size: [0.15, 0.4],
        colour: [[1.0, 0.8, 0.3, 1.0], [1.0, 0.2, 0.0, 0.0]],
        texture: 0,
        blend: BLEND_ADD,
        soft: true,
        seed: 21,
        ceiling: 120,
    };
    let at = Transform::from_xyz(-3.0, 0.3, 2.0).with_rotation(Quat::from_rotation_z(0.3));
    const STEPS: u32 = 30;

    // The ball falls through all of this, so every frame commits.
    let (scene, drawn) = coloured(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let spray = game.emitter(at, params.clone(), None).unwrap();
    for _ in 0..STEPS {
        game.frame().unwrap();
    }
    let (sprays, placements, commits) = (game.link().sprays, game.link().placements, game.link().commits);
    assert_eq!(game.app.world().get::<Spray>(spray).unwrap().age(), 0.5);
    // One step, one emitter sent: its numbers, and never a particle.
    assert_eq!(sprays, u64::from(STEPS));
    let bytes = game.link().last_bytes;
    assert!(bytes < 400, "a frame with a moving ball and a spray put {bytes} bytes on the channel");
    game.quit().unwrap();
    let drawn = drawn.recv_timeout(Duration::from_secs(60)).unwrap();

    // The same play without a spray; before its last frame the emitter is
    // put into the scene by hand, at the age the spray had reached.
    let by_hand = |age: f32| {
        let (scene, seen) = coloured(&store);
        let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
        for _ in 1..STEPS {
            game.frame().unwrap();
        }
        let turned = [-(0.3f32.sin()), 0.3f32.cos(), 0.0];
        let emitter = EmitterParams { origin: [-3.0, 0.3, 2.0], direction: turned, age, ..params.clone() };
        game.link_mut().scene().emitter(&emitter, None).unwrap();
        game.frame().unwrap();
        let counts = (game.link().placements, game.link().commits);
        game.quit().unwrap();
        (seen.recv_timeout(Duration::from_secs(60)).unwrap(), counts)
    };
    let (expected, counts) = by_hand(0.5);
    // A spray costs no placement, and no commit in any frame: one more in
    // all, the level with its spray put on show before the first step.
    assert_eq!((placements, commits), (counts.0, counts.1 + 1));
    let differ = |a: &[[f32; 4]], b: &[[f32; 4]]| {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.01)).count()
    };
    let (bare, _) = {
        let (scene, seen) = coloured(&store);
        let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
        for _ in 0..STEPS {
            game.frame().unwrap();
        }
        game.quit().unwrap();
        (seen.recv_timeout(Duration::from_secs(60)).unwrap(), ())
    };
    let touched = differ(&expected, &bare);
    let wrong = differ(&drawn, &expected);
    let (late, _) = by_hand(0.45);
    let stale = differ(&drawn, &late);
    println!("a spray against its emitter set by hand: {touched} px touched by particles, {wrong} differ; a twentieth of a second behind: {stale} differ");
    assert!(touched > 300, "particles touch only {touched} pixels");
    assert!(wrong * 100 <= touched, "{wrong} pixels differ from the emitter set by hand");
    assert!(stale * 4 > touched, "an emitter a twentieth of a second behind went unnoticed ({stale})");

    // A stopped spray is not sent again, and keeps its age.
    let (scene, frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let spray = game.emitter(at, params.clone(), None).unwrap();
    for _ in 0..5 {
        game.frame().unwrap();
    }
    game.app.world_mut().get_mut::<Spray>(spray).unwrap().running = false;
    for _ in 0..5 {
        game.frame().unwrap();
    }
    assert_eq!(game.link().sprays, 5);
    assert_eq!(game.app.world().get::<Spray>(spray).unwrap().age(), 5.0 / 60.0);
    // Moved, it goes once more: where it is belongs to its numbers.
    game.app.world_mut().get_mut::<Transform>(spray).unwrap().translation.x = -2.0;
    game.frame().unwrap();
    assert_eq!(game.link().sprays, 6);
    game.quit().unwrap();
    frames.recv_timeout(Duration::from_secs(60)).unwrap();

    // An emitter out of range ends the game at its first frame, by the
    // worker's refusal.
    let (scene, frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    game.emitter(at, EmitterParams { ceiling: 100, ..params }, None).unwrap();
    let refused = game.frame().unwrap_err();
    println!("an emitter whose ceiling is too small: {refused}");
    drop(game);
    frames.recv_timeout(Duration::from_secs(60)).unwrap();
}

/// The toon stage the renderer's own tests draw with: the system's
/// fragment stage with `ludus-cook/fixtures/toon.surface.glsl` in it.
fn toon_stage() -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders/toon.surface.spv");
    std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}; run `sh ludus-render/shaders/build.sh`"))
}

#[test]
fn a_look_set_by_the_game_is_the_stage_set_by_hand_and_costs_only_its_numbers() {
    let store = Store::new("look");
    let geometry = store.put(&cube());
    let stage = store.put(&toon_stage());
    let base = [0.8, 0.1, 0.1];
    // Three steps of light, the top one at 1.2, a blue dark side.
    let mut own = [0.0f32; 16];
    own[..2].copy_from_slice(&[3.0, 1.2]);
    own[4..7].copy_from_slice(&[0.1, 0.1, 0.5]);
    let mut fewer = own;
    fewer[0] = 1.0;
    const STEPS: u32 = 30;
    let differ = |a: &[[f32; 4]], b: &[[f32; 4]]| {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.01)).count()
    };

    // The ball falls through all of this, so every frame commits. The
    // look's numbers change before the last frame.
    let (scene, drawn) = coloured(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let ball = game.named("ball").unwrap();
    game.restage(ball, stage, base, own).unwrap();
    for _ in 1..STEPS {
        game.frame().unwrap();
    }
    assert_eq!(game.link().looks, 0, "a look whose numbers stand was sent again");
    let (placements, commits) = (game.link().placements, game.link().commits);
    game.app.world_mut().get_mut::<Look>(ball).unwrap().own = fewer;
    game.frame().unwrap();
    assert_eq!(game.link().looks, 1);
    // That frame: the ball's place and the look's sixteen numbers.
    let bytes = game.link().last_bytes;
    assert!(bytes < 300, "a frame with a moving ball and a look's new numbers put {bytes} bytes on the channel");
    assert_eq!((game.link().placements, game.link().commits), (placements + 1, commits + 1));
    game.quit().unwrap();
    let drawn = drawn.recv_timeout(Duration::from_secs(60)).unwrap();

    // The same play with the stage put on the ball by hand, through the
    // scene, before its last frame; and with no stage.
    let by_hand = |own: Option<[f32; 16]>| {
        let (scene, seen) = coloured(&store);
        let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
        let ball = game.named("ball").unwrap();
        for _ in 1..STEPS {
            game.frame().unwrap();
        }
        if let Some(own) = own {
            let model = game.app.world().get::<Drawn>(ball).unwrap().model();
            let mut link = game.link_mut();
            let scene = link.scene();
            let named = scene.stage_asset(stage).unwrap();
            let staged = scene.staged(base, None, named, own).unwrap();
            // Where the ball is now; the last frame places it again where
            // it has got to. It has not touched anything, so it is unturned.
            let at = [[0.5, 0.0, 0.0, 0.0], [0.0, 0.5, 0.0, 3.0], [0.0, 0.0, 0.5, 0.0]];
            let dressed = scene.dress(model, staged.material(), at).unwrap();
            drop(link);
            game.app.world_mut().entity_mut(ball).insert(Drawn::new(dressed, &Transform::default()));
        }
        game.frame().unwrap();
        game.quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let expected = by_hand(Some(fewer));
    let plain = by_hand(None);
    let stale = by_hand(Some(own));
    let touched = differ(&expected, &plain);
    let wrong = differ(&drawn, &expected);
    let late = differ(&drawn, &stale);
    println!("a look against its stage set by hand: {touched} px changed by the stage, {wrong} differ; with the numbers before: {late} differ");
    assert!(touched > 300, "the stage changes only {touched} pixels");
    assert_eq!(wrong, 0, "{wrong} pixels differ from the stage set by hand");
    assert!(late * 4 > touched, "a look's new numbers went unnoticed ({late})");

    // A level whose index gives the ball's material that look plays the
    // same picture with no word from the game, and the ball has its Look.
    let (scene, seen) = coloured(&store);
    let mut index = level(geometry);
    index.looks.push(index::Look { material: 1, stage, own: fewer });
    let index = Index::decode(&index.encode().unwrap()).unwrap();
    let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
    let ball = game.named("ball").unwrap();
    assert_eq!(game.app.world().get::<Look>(ball).unwrap().own, fewer);
    let ground = game.named("ground").unwrap();
    assert!(game.app.world().get::<Look>(ground).is_none());
    for _ in 0..STEPS {
        game.frame().unwrap();
    }
    assert_eq!(game.link().looks, 0);
    game.quit().unwrap();
    let levelled = differ(&seen.recv_timeout(Duration::from_secs(60)).unwrap(), &expected);
    assert_eq!(levelled, 0, "{levelled} pixels of a level's look differ from the stage set by hand");

    // A stage the title's store lacks ends the game at its next frame, as
    // any asset it lacks does.
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let ball = game.named("ball").unwrap();
    game.restage(ball, [9; 32], base, own).unwrap();
    let said = game.frame().unwrap_err();
    assert!(said.contains("unavailable"), "{said}");

    // A module the title has that is no stage (the system's own particle
    // stage: it discards) is refused by name, at the latest by the frame
    // that would draw with it.
    let other = store.put(&std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders/particle.frag.spv")).unwrap());
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let ball = game.named("ball").unwrap();
    let said = match game.restage(ball, other, base, own) {
        Err(refused) => refused.to_string(),
        Ok(()) => game.frame().unwrap_err(),
    };
    println!("a module that is no stage: {said}");
    assert!(said.contains("stage: "), "{said}");

    // Nor is a marker that was never a model's entity restaged.
    let (scene, _frames) = worker(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let nothing = game.app.world_mut().spawn(Transform::default()).id();
    assert!(game.restage(nothing, stage, base, own).is_err());
    game.frame().unwrap();
    game.quit().unwrap();
}

#[test]
fn a_levels_lights_are_the_lights_set_by_hand_and_light_what_is_near_them() {
    let store = Store::new("lights");
    let geometry = store.put(&cube());
    const STEPS: u32 = 30;
    let differ = |a: &[[f32; 4]], b: &[[f32; 4]]| {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.01)).count()
    };
    let lamp = ludus_scene::Light {
        position: [1.5, 2.0, 1.5],
        power: [900.0, 600.0, 300.0],
        range: 9.0,
        spot: 0,
        direction: [0.0; 3],
        cone: [0.0; 2],
        shadow: 0,
    };
    let torch = ludus_scene::Light {
        position: [-2.0, 3.0, 0.0],
        power: [0.0, 400.0, 1200.0],
        range: 8.0,
        spot: 1,
        direction: [0.0, -1.0, 0.0],
        cone: [0.3, 0.6],
        shadow: 1,
    };
    let play = |lights: Vec<ludus_scene::Light>| {
        let (scene, seen) = coloured(&store);
        let mut index = level(geometry);
        index.lights = lights;
        let index = Index::decode(&index.encode().unwrap()).unwrap();
        let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
        for _ in 0..STEPS {
            game.frame().unwrap();
        }
        game.quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let (dark, lit) = (play(Vec::new()), play(vec![lamp.clone(), torch.clone()]));

    // The same play with the lights put in by hand, the torch first
    // somewhere else and then moved to its place.
    let (scene, seen) = coloured(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    for _ in 1..STEPS {
        game.frame().unwrap();
    }
    let mut link = game.link_mut();
    let scene = link.scene();
    scene.light(&lamp).unwrap();
    let moved = scene.light(&ludus_scene::Light { position: [5.0, 1.0, 5.0], ..torch.clone() }).unwrap();
    scene.set_light(moved, &torch).unwrap();
    drop(link);
    game.frame().unwrap();
    game.quit().unwrap();
    let expected = seen.recv_timeout(Duration::from_secs(60)).unwrap();

    // A level's lights that the game changes: put out they are none, and
    // a change goes once.
    let (scene, seen) = coloured(&store);
    let mut index = level(geometry);
    index.lights = vec![lamp.clone(), torch.clone()];
    let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
    for step in 1..STEPS {
        if step == 20 {
            let world = game.app.world_mut();
            for mut shine in world.query::<&mut ludus::Shine>().iter_mut(world) {
                shine.light.power = [0.0; 3];
            }
        }
        game.frame().unwrap();
    }
    game.frame().unwrap();
    game.quit().unwrap();
    let out = seen.recv_timeout(Duration::from_secs(60)).unwrap();
    assert_eq!(differ(&out, &dark), 0, "lights put out still shine");

    let (touched, wrong) = (differ(&lit, &dark), differ(&lit, &expected));
    // More lights in one place than a cell keeps: the game can ask how
    // many its picture lacks.
    let (scene, seen) = coloured(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    game.frame().unwrap();
    assert_eq!(drawn(&mut game).lights_left_out, 0);
    let mut link = game.link_mut();
    for _ in 0..40 {
        link.scene().light(&lamp).unwrap();
    }
    drop(link);
    game.frame().unwrap();
    let lacking = drawn(&mut game).lights_left_out;
    game.quit().unwrap();
    seen.recv_timeout(Duration::from_secs(60)).unwrap();
    assert!(lacking >= 8, "forty lights in one place leave out {lacking}");

    println!("a level's lights against the lights set by hand: {touched} px lit by them, {wrong} differ; forty in one place leave out {lacking}");
    assert!(touched > lit.len() / 20, "the lights reach {touched} px");
    assert_eq!(wrong, 0);
}

#[test]
fn a_levels_finish_is_the_finish_set_by_hand_and_no_plain_material() {
    let store = Store::new("finish");
    let geometry = store.put(&cube());
    const STEPS: u32 = 30;
    let differ = |a: &[[f32; 4]], b: &[[f32; 4]]| {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.01)).count()
    };
    // The ball's material, material 1 of the level: polished metal.
    let finish = index::Finish {
        material: 1,
        metallic: 1.0,
        roughness: 0.3,
        measures: None,
        normal: None,
        normal_scale: 1.0,
        occlusion: None,
        occlusion_strength: 1.0,
        emissive: [0.0, 0.0, 0.2],
        emissive_texture: None,
        opacity: 1.0,
        alpha: index::Alpha::Opaque,
    };
    let play = |finishes: Vec<index::Finish>| {
        let (scene, seen) = coloured(&store);
        let mut index = level(geometry);
        index.finishes = finishes;
        let index = Index::decode(&index.encode().unwrap()).unwrap();
        let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
        for _ in 0..STEPS {
            game.frame().unwrap();
        }
        game.quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let (plain, finished) = (play(Vec::new()), play(vec![finish]));

    // The same play with the finish set by hand on the ball, as the look's
    // test sets its stage.
    let (scene, seen) = coloured(&store);
    let mut game = Game::open(scene, &level(geometry), Clock::Stepped).unwrap();
    let ball = game.named("ball").unwrap();
    for _ in 1..STEPS {
        game.frame().unwrap();
    }
    let model = game.app.world().get::<Drawn>(ball).unwrap().model();
    let mut link = game.link_mut();
    let scene = link.scene();
    let by_hand = ludus_scene::Finish {
        metallic: finish.metallic,
        roughness: finish.roughness,
        measures: None,
        normal: None,
        normal_scale: finish.normal_scale,
        occlusion: None,
        occlusion_strength: finish.occlusion_strength,
        emissive: finish.emissive,
        emissive_texture: None,
        opacity: 1.0,
        alpha: ludus_scene::Alpha::Opaque,
    };
    let material = scene.finish([0.8, 0.1, 0.1], None, &by_hand).unwrap();
    let at = [[0.5, 0.0, 0.0, 0.0], [0.0, 0.5, 0.0, 3.0], [0.0, 0.0, 0.5, 0.0]];
    let dressed = scene.dress(model, material, at).unwrap();
    drop(link);
    game.app.world_mut().entity_mut(ball).insert(Drawn::new(dressed, &Transform::default()));
    game.frame().unwrap();
    game.quit().unwrap();
    let expected = seen.recv_timeout(Duration::from_secs(60)).unwrap();

    let (touched, wrong) = (differ(&finished, &plain), differ(&finished, &expected));
    println!("a level's finish against the finish set by hand: {touched} px changed by the finish, {wrong} differ");
    assert!(touched > 300, "the finish changes only {touched} pixels");
    assert_eq!(wrong, 0, "{wrong} pixels differ from the finish set by hand");
}

#[test]
fn an_entity_out_of_the_picture_is_not_drawn_and_a_second_is_the_same_somewhere_else() {
    let store = Store::new("twin");
    let (positions, triangles, skin) = arm();
    let arm = store.put(&cook_skinned_geometry(&positions, &triangles, None, None, Some(&skin)).unwrap());
    let cube = store.put(&cube());
    let bend = |game: &mut Game, entity| {
        game.app.world_mut().get_mut::<Rig>(entity).unwrap().joints[1].rotation = Quat::from_rotation_z(0.7);
    };
    let there = Transform { translation: Vec3::new(0.5, -0.4, 0.0), rotation: Quat::from_rotation_y(0.3), scale: Vec3::splat(0.8) };
    // For the arm and for a plain model: the level's own picture with the
    // thing at `there`, and one where a second of it is there and the first
    // is out.
    for (name, index) in [("arm", arm_level(arm, true)), ("marker", level(cube))] {
        let play = |act: &dyn Fn(&mut Game, Entity)| {
            let (scene, seen) = coloured(&store);
            let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
            let entity = game.named(name).unwrap();
            if name == "arm" {
                bend(&mut game, entity);
            }
            game.show().unwrap();
            act(&mut game, entity);
            game.show().unwrap();
            game.quit().unwrap();
            seen.recv_timeout(Duration::from_secs(60)).unwrap()
        };
        let plain = play(&|_, _| ());
        let moved = play(&|game, entity| *game.app.world_mut().get_mut::<Transform>(entity).unwrap() = there);
        let out = play(&|game, entity| game.show_entity(entity, false).unwrap());
        assert!(moved != plain && out != plain && out != moved, "{name}");
        // Out and in again, and asked for twice, it is as it was.
        let back = play(&|game, entity| {
            for shown in [true, false, false, true, true] {
                game.show_entity(entity, shown).unwrap();
                game.show().unwrap();
            }
        });
        assert!(back == plain, "{name} did not come back as it was");
        // Moved while it is out, it comes back there.
        let elsewhere = play(&|game, entity| {
            game.show_entity(entity, false).unwrap();
            *game.app.world_mut().get_mut::<Transform>(entity).unwrap() = there;
            game.show().unwrap();
            game.show_entity(entity, true).unwrap();
        });
        assert!(elsewhere == moved, "{name} came back somewhere else");
        // Of one that is out, and of one that is in and goes after.
        for first in [true, false] {
            let second = play(&|game, entity| {
                if first {
                    game.show_entity(entity, false).unwrap();
                }
                let second = game.twin(entity, there).unwrap();
                assert!(second != entity && game.app.world().get::<Name>(second).is_none());
                game.show_entity(entity, false).unwrap();
            });
            assert!(second == moved, "{name}: a second is not the first moved");
        }
        // A pick finds the second, and not what is out.
        let (scene, _seen) = coloured(&store);
        let mut game = Game::open(scene, &index, Clock::Stepped).unwrap();
        let entity = game.named(name).unwrap();
        let second = game.twin(entity, there).unwrap();
        game.show_entity(entity, false).unwrap();
        game.settle().unwrap();
        let mut found = std::collections::HashSet::new();
        for y in (0..180u16).step_by(12) {
            for x in (0..320u16).step_by(24) {
                found.extend(game.pick(Vec2::new(f32::from(x), f32::from(y))).unwrap().map(|(entity, _)| entity));
            }
            *game.app.world_mut().get_mut::<Transform>(second).unwrap() = Transform { translation: there.translation + Vec3::Y * 1e-3 * f32::from(y), ..there };
            game.show().unwrap();
        }
        assert!(found.contains(&second) && !found.contains(&entity), "{name}");
        game.quit().unwrap();
    }
    // Nothing drawn has no second.
    let (scene, _seen) = coloured(&store);
    let mut game = Game::open(scene, &level(cube), Clock::Stepped).unwrap();
    let bare = game.app.world_mut().spawn(Transform::IDENTITY).id();
    assert!(game.twin(bare, there).is_err());
    game.quit().unwrap();
}

#[test]
fn a_level_without_a_view_opens_and_is_seen_as_the_game_then_says() {
    let store = Store::new("viewless");
    let whole = level(store.put(&cube()));
    let camera = whole.camera.unwrap();
    let play = |index: &Index, view: Option<View>| {
        let (scene, seen) = coloured(&store);
        let mut game = Game::open(scene, index, Clock::Stepped).unwrap();
        assert_eq!(game.app.world().get_resource::<View>().is_some(), index.camera.is_some());
        if let Some(view) = view {
            game.app.insert_resource(view);
        }
        game.show().unwrap();
        game.quit().unwrap();
        seen.recv_timeout(Duration::from_secs(60)).unwrap()
    };
    let bare = Index { camera: None, ..whole.clone() };
    let view = View {
        origin: Vec3::from(camera.origin),
        rotation: Quat::from_array(camera.rotation),
        field_of_view: camera.field_of_view,
        aspect: camera.aspect,
    };
    assert!(play(&bare, Some(view)) == play(&whole, None));
    play(&bare, None);
}
