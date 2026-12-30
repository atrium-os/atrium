//! ludus-yard --bundle DIR --worker FILE --shaders DIR
//!            [--frames N] [--input FILE] [--extent WxH] [--dump-last FILE]
//! ludus-yard --bundle DIR --scene stdin [--frames N] [--input FILE]
//! ludus-yard                       (as a signed bundle's entry)
//!
//! The yard, on a development host. `--bundle` is what `ludus-cook` wrote:
//! `scene.ludus` and `assets/`. The game reads the index, and of the assets
//! only the clips its figures play; the worker it starts (`--worker`,
//! `--shaders`) loads meshes and textures by hash.
//!
//! A level with a model named `fountain` gets a spray of particles from it.
//! A level with a model named `waver` under a skin, and a clip `wave` for
//! it, has it sway for as long as the game runs.
//!
//! A level with a model named `walker` under a skin has it stand with both
//! feet on the ground there is, until the ball comes near: then it falls,
//! and stands again when the course starts again.
//!
//! With `--frames` the game runs that many simulation steps, one a frame,
//! and stops; without, it runs by the wall clock until its input ends.
//! `--input` is a script of what the player holds, one change a line:
//!
//! ```text
//! 30 press right
//! 90 release right
//! 120 pause 2000
//! ```
//!
//! (`pause` stands still before that frame for so many milliseconds.)
//!
//! `--saves DIR` keeps where the ball lay when the play ended, and the next
//! play starts it there (`--saves home`: under the game's own home).
//!
//! `--sound FILE` writes what the game sounds like, mono 48 kHz `f32`s, 800
//! frames a step; `--sound system` plays it through the system's audio
//! service, and plays on without where there is none. The yard's one sound
//! is a knock when the ball's speed changes sharply.
//!
//! On leaving it prints where every named model is, and what went over the
//! scene channel.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ludus::host::{spawn_worker, WorkerOptions};
use ludus::play::{Opening, Player, Window};
use ludus::prelude::*;
use ludus::{Bend, Part};
use ludus::Index;

/// The largest index or input script the game will read.
const MAX_FILE: u64 = 16 << 20;
/// How hard a held direction pushes the ball each step, in newton seconds,
/// in a level that has no value `push`.
const PUSH: f32 = 0.05;

/// The ball fells the walker from this near to its hips, over the ground.
const FELLS: f32 = 0.8;

/// How the walker stands, and what it falls apart into.
fn walker_of(rig: &Rig) -> Option<(Stance, Ragdoll)> {
    let leg = |side: &str| [format!("walker-hip.{side}"), format!("walker-knee.{side}"), format!("walker-ankle.{side}")];
    let (left, right) = (leg("l"), leg("r"));
    let legs = [left.each_ref().map(String::as_str), right.each_ref().map(String::as_str)];
    let stance = Stance::new(rig, "walker-hips", &legs, 0.08, Vec3::X)?;
    // It faces +x: about z a knee bends back, an elbow forward.
    let knee = Bend::Hinge { axis: Vec3::Z, from: -2.2, to: 0.0 };
    let elbow = Bend::Hinge { axis: Vec3::Z, from: 0.0, to: 2.2 };
    let bone = |joint: &str, end: &str, radius, bend| {
        Part::bone(rig, &format!("walker-{joint}"), &format!("walker-{end}"), radius, bend)
    };
    let tip = |joint: &str, to, radius, bend| Some(Part { joint: rig.joint(&format!("walker-{joint}"))?, to, radius, bend });
    let mut parts = vec![
        bone("hips", "chest", 0.12, Bend::Ball(0.5))?,
        bone("chest", "head", 0.12, Bend::Ball(0.4))?,
        tip("head", Vec3::Y * 0.15, 0.09, Bend::Ball(0.6))?,
    ];
    for side in ["l", "r"] {
        let (arm, fore) = (format!("arm.{side}"), format!("elbow.{side}"));
        let [hip, shin, foot] = ["hip", "knee", "ankle"].map(|joint| format!("{joint}.{side}"));
        parts.extend([
            bone(&arm, &fore, 0.05, Bend::Ball(1.4))?,
            tip(&fore, Vec3::NEG_Y * 0.24, 0.04, elbow)?,
            bone(&hip, &shin, 0.07, Bend::Ball(1.0))?,
            bone(&shin, &foot, 0.06, knee)?,
            tip(&foot, Vec3::X * 0.14, 0.04, Bend::Ball(0.5))?,
        ]);
    }
    Some((stance, Ragdoll { parts, density: 1000.0, damping: 0.3 }))
}

/// The yard's one rule: the held direction pushes the ball.
fn steer(hard: f32) -> impl FnMut(Res<Input>, ResMut<Physics>, Query<(&Body, &Name)>) {
    move |input, mut physics, bodies| {
        let push = Vec3::new(input.axis(Button::LEFT, Button::RIGHT), 0.0, input.axis(Button::UP, Button::DOWN));
        if push == Vec3::ZERO {
            return;
        }
        for (body, name) in &bodies {
            if name.as_str() == "ball" {
                physics.push(*body, push * hard);
            }
        }
    }
}

/// How near the goal's middle the ball's must come, over the ground, to
/// have reached it.
const GOAL_REACH: f32 = 1.0;
/// The save that keeps the fewest steps a play took to reach the goal.
const BEST: &str = "best";

/// The steps a best-time save holds.
fn best_from(save: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(save).ok()?;
    let steps: u64 = text.strip_prefix("steps ")?.trim_end().parse().ok()?;
    (steps > 0).then_some(steps)
}

/// Where the following camera sits from the ball: behind and above.
const FOLLOW: Vec3 = Vec3::new(0.0, 3.5, 7.0);

/// The camera goes with the ball and looks at it.
fn follow(mut view: ResMut<View>, bodies: Query<(&Transform, &Name), With<Body>>) {
    for (at, name) in &bodies {
        if name.as_str() == "ball" {
            let next = view.looking_at(at.translation + FOLLOW, at.translation);
            // Writing only a change keeps a still ball from costing a commit.
            if *view != next {
                *view = next;
            }
        }
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let size = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.len();
    if size > MAX_FILE {
        return Err(format!("{}: too large", path.display()));
    }
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// What a script says besides buttons: the frames to hold at, and the
/// frames to stand still at with how long for, in milliseconds.
#[derive(Default)]
struct Stops {
    holds: Vec<u64>,
    pauses: BTreeMap<u64, u64>,
}

/// The longest a script may have the game stand still at one frame.
const MAX_PAUSE_MS: u64 = 60_000;

/// Take what the player did into the game's input. How many buttons went
/// down, the places clicked in the scene, and whether the window was closed.
fn look(player: &mut Player, game: &mut Game, window: &mut Window) -> Result<(usize, Vec<Vec2>, bool), String> {
    let happened = window.happened()?;
    game.hear().map_err(|e| e.to_string())?;
    let mut input = game.input();
    let downs = player.take(&mut input, &happened);
    let clicks = input.happened().iter().filter_map(|event| match *event {
        ludus::Heard::Button { x, y, pressed: true, .. } => Some(Vec2::new(x, y)),
        _ => None,
    });
    Ok((downs, clicks.collect(), happened.closed))
}

/// Open the window described by the bundle's `window` file, "SCENE_WIDTH
/// SCENE_HEIGHT X Y" in logical points.
fn open_window(text: &str) -> Result<Window, String> {
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let [w, h, x, y] = words.as_slice() else {
        return Err("window: expected `WIDTH HEIGHT X Y`".into());
    };
    let number = |s: &str, most: u16| s.parse::<u16>().ok().filter(|n| *n <= most).ok_or("window: bad number".to_string());
    let scene = (number(w, 4096)?.into(), number(h, 4096)?.into());
    let at = (number(x, 16_384)?.into(), number(y, 16_384)?.into());
    Window::open(&Opening { title: "Ludus yard", scene, line: true, at: Some(at) })
}

/// The clicks answered in one look; more in a frame are no person's.
const MAX_CLICKS: usize = 4;

/// Say what the player clicked, by the level's name for it.
fn say_clicked(game: &mut Game, clicks: &[Vec2]) -> Result<(), String> {
    for at in clicks.iter().take(MAX_CLICKS) {
        let on = game.pick(*at).map_err(|e| e.to_string())?.map(|(entity, _)| entity);
        let world = game.app.world();
        let name = match on.map(|on| (world.get::<Name>(on), world.get::<Row>(on))) {
            None => "nothing".into(),
            Some((Some(name), _)) => name.to_string(),
            Some((None, Some(row))) => format!("crate {}", row.row()),
            Some((None, None)) => "something".into(),
        };
        println!("clicked {:.1} {:.1} {name}", at.x, at.y);
    }
    Ok(())
}

/// The input script: frame number to the changes made before that frame.
fn script(text: &str) -> Result<(BTreeMap<u64, Vec<(bool, Button)>>, Stops), String> {
    let mut changes: BTreeMap<u64, Vec<(bool, Button)>> = BTreeMap::new();
    let mut stops = Stops::default();
    for (n, line) in text.lines().enumerate() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let bad = || format!("input line {}: expected FRAME press|release BUTTON", n + 1);
        if let [frame, "hold"] = words.as_slice() {
            // Before this frame, say so and wait to be told to go on.
            stops.holds.push(frame.parse().map_err(|_| format!("input line {}: bad frame", n + 1))?);
            continue;
        }
        if let [frame, "pause", ms] = words.as_slice() {
            // Before this frame, say so and stand still for that long: a
            // game nobody holds can still be looked at.
            let frame = frame.parse().map_err(|_| format!("input line {}: bad frame", n + 1))?;
            let ms = ms.parse().ok().filter(|ms| *ms <= MAX_PAUSE_MS);
            stops.pauses.insert(frame, ms.ok_or(format!("input line {}: bad pause", n + 1))?);
            continue;
        }
        if let [frame, "end"] = words.as_slice() {
            // Ends an autoplay script; `--frames` carries the number.
            let _: u64 = frame.parse().map_err(|_| bad())?;
            continue;
        }
        let [frame, change, button] = words.as_slice() else {
            if words.is_empty() {
                continue;
            }
            return Err(bad());
        };
        let frame: u64 = frame.parse().map_err(|_| bad())?;
        let press = match *change {
            "press" => true,
            "release" => false,
            _ => return Err(bad()),
        };
        let button = match *button {
            "left" => Button::LEFT,
            "right" => Button::RIGHT,
            "up" => Button::UP,
            "down" => Button::DOWN,
            "action" => Button::ACTION,
            _ => return Err(bad()),
        };
        changes.entry(frame).or_default().push((press, button));
    }
    Ok((changes, stops))
}

/// Tell whoever launched the game that it has reached `frame`, on standard
/// output, and wait there for an answer. Standard output is then a socket:
/// this is how a gate holds a game still while it inspects its jail. `GO`
/// lets the game go on (`false`); `K?` asks it to stay until a key has gone
/// down in its window or over the scene in it, and to say so (`true`), after which the gate answers
/// again without a new announcement.
fn hold(frame: u64, announce: bool) -> Result<bool, String> {
    use std::io::{Read, Write};
    use std::os::fd::AsFd;
    let fd = std::io::stdout().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?;
    let mut control = std::os::unix::net::UnixStream::from(fd);
    control.set_read_timeout(Some(std::time::Duration::from_secs(120))).map_err(|e| format!("hold: {e}"))?;
    if announce {
        writeln!(control, "holding {frame}").map_err(|e| format!("hold: {e}"))?;
    }
    let mut answer = [0u8; 3];
    control.read_exact(&mut answer).map_err(|e| format!("hold: {e}"))?;
    match &answer {
        b"GO\n" => Ok(false),
        b"K?\n" => Ok(true),
        _ => Err("hold: expected GO or K?".into()),
    }
}

/// The change of speed in one step that counts as a knock, in metres a second.
const KNOCK: f32 = 1.0;
/// The yard's one save.
const SAVE: &str = "yard";
/// The farthest from the middle a saved ball may say it is, in metres.
const SAVE_REACH: f32 = 1000.0;

/// A save's ball: `ball X Y Z`, three finite numbers within reach.
fn ball_from(save: &[u8]) -> Option<Vec3> {
    let text = std::str::from_utf8(save).ok()?;
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    let ["ball", x, y, z] = words.as_slice() else {
        return None;
    };
    let at = Vec3::new(x.parse().ok()?, y.parse().ok()?, z.parse().ok()?);
    (at.is_finite() && at.abs().max_element() <= SAVE_REACH).then_some(at)
}

fn run() -> Result<(), String> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        // A signed bundle's entry takes no arguments. The bundle is the
        // directory above the program's, the scene is on standard input,
        // and a bundle that carries `autoplay` plays that script and stops.
        // In its jail the bundle is the root, which is also the answer
        // when the system cannot name the program's own path.
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/bin/yard"));
        let bundle = exe.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
        // Whoever started the game with a socket for its standard input
        // made the scene channel themselves; launched the ordinary way, the
        // game asks the system for its scene.
        let handed = {
            use std::os::fd::AsFd;
            use std::os::unix::fs::FileTypeExt;
            let input = std::io::stdin().as_fd().try_clone_to_owned().map(std::fs::File::from);
            input.and_then(|f| f.metadata()).is_ok_and(|m| m.file_type().is_socket())
        };
        let scene = if handed { "stdin" } else { "system" };
        args = vec!["--scene".into(), scene.into(), "--bundle".into(), bundle.display().to_string()];
        // Launched the ordinary way the game has lasting data of its own,
        // and keeps where the ball is from one play to the next.
        if !handed {
            args.extend(["--saves".into(), "home".into(), "--sound".into(), "system".into()]);
        }
        // A bundle that carries `crates` drops that many beside the course.
        match std::fs::read_to_string(bundle.join("crates")) {
            Ok(text) => args.extend(["--crates".into(), text.trim().to_string()]),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("crates: {e}")),
        }
        let autoplay = bundle.join("autoplay");
        if autoplay.exists() {
            let text = String::from_utf8(read(&autoplay)?).map_err(|_| "autoplay is not text".to_string())?;
            let frames = text
                .lines()
                .find_map(|l| l.strip_suffix(" end"))
                .ok_or("autoplay has no `N end` line")?
                .to_string();
            args.extend(["--frames".into(), frames, "--input".into(), autoplay.display().to_string()]);
        }
    }
    let mut options: BTreeMap<&str, &str> = BTreeMap::new();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let known =
            ["--bundle", "--worker", "--shaders", "--frames", "--input", "--extent", "--dump-last", "--scene", "--saves", "--sound", "--camera", "--crates"];
        if !known.contains(&pair[0].as_str()) || options.insert(&pair[0], &pair[1]).is_some() {
            return Err(format!("{}: not an option, or given twice", pair[0]));
        }
    }
    if !pairs.remainder().is_empty() {
        return Err("an option lacks its value".into());
    }
    let need = |key: &str| options.get(key).copied().ok_or(format!("{key} is needed"));
    let bundle = PathBuf::from(need("--bundle")?);
    // A bundle that carries `window` opens the game's own window before
    // anything else and says its embed token, so that whoever started the
    // game can have the scene's picture placed inside it.
    let mut window = match std::fs::read_to_string(bundle.join("window")) {
        Ok(text) => {
            let window = open_window(&text)?;
            println!("window {:032x}", u128::from_be_bytes(window.token()));
            Some(window)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("window: {e}")),
    };
    let frames: Option<u64> = match options.get("--frames") {
        Some(n) => Some(n.parse().map_err(|_| "--frames takes a number".to_string())?),
        None => None,
    };
    let (width, height) = match options.get("--extent") {
        None => (1280, 720),
        Some(extent) => {
            let parsed = extent.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
            parsed.ok_or("--extent takes WIDTHxHEIGHT".to_string())?
        }
    };
    let (changes, Stops { holds, pauses }) = match options.get("--input") {
        Some(path) => script(&String::from_utf8(read(Path::new(path))?).map_err(|_| "input is not text".to_string())?)?,
        None => (BTreeMap::new(), Stops::default()),
    };

    let index = Index::decode(&read(&bundle.join("scene.ludus"))?).map_err(|e| format!("scene.ludus: {e}"))?;
    // The game's connection to limend lasts as long as its scene does.
    let mut limend = None;
    let (scene, mut worker) = match options.get("--scene").copied() {
        // Started by the system: the scene channel is already open.
        Some("stdin") => {
            use std::os::fd::AsFd;
            let fd = std::io::stdin().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?;
            let scene = ludus::Scene::connect(std::os::unix::net::UnixStream::from(fd)).map_err(|e| e.to_string())?;
            (scene, None)
        }
        // Launched the ordinary way: limend starts the worker, binds its
        // window into the game's, and pairs the two with a private channel.
        Some("system") => {
            let window = window.as_ref().ok_or("a scene from the system needs the game's window")?;
            let mut parent = limen::client::Parent::connect().map_err(|e| format!("limend: {e:?}"))?;
            let granted = ludus::system::scene(
                &mut parent,
                &ludus::system::Ask {
                    window: window.token(),
                    assets: Some(&bundle.join("assets")),
                    extent: window.scene(),
                    scene_limit: 64 << 20,
                },
            )
            .map_err(|e| format!("scene: {e}"))?;
            parent.place(granted.embed, Some(window.scene_rect())).map_err(|e| format!("limend: place: {e:?}"))?;
            println!("scene {} on {}", granted.embed, granted.adapter);
            limend = Some(parent);
            (granted.scene, None)
        }
        Some(_) => return Err("--scene takes stdin or system".into()),
        None => {
            let (scene, child) = spawn_worker(&WorkerOptions {
                worker: Path::new(need("--worker")?),
                shaders: Path::new(need("--shaders")?),
                assets: &bundle.join("assets"),
                width,
                height,
                scene_limit: 64 << 20,
                dump_last: options.get("--dump-last").map(PathBuf::from),
            })
            .map_err(|e| e.to_string())?;
            (scene, Some(child))
        }
    };

    let clock = if frames.is_some() { Clock::Stepped } else { Clock::Wall };
    let mut game = Game::open(scene, &index, clock).map_err(|e| e.to_string())?;
    let push = if game.values().has("push") { game.values().number("push")? as f32 } else { PUSH };
    game.app.add_systems(FixedUpdate, steer(push).in_set(Simulate::Control));
    match options.get("--camera").copied() {
        None | Some("fixed") => {}
        Some("follow") => {
            game.app.add_systems(PostUpdate, follow.before(Draw));
        }
        Some(other) => return Err(format!("--camera {other}: fixed or follow")),
    }
    // What the opened level holds on the device, once the worker has drawn
    // it: a commit does not wait for its frame, and the device is filled
    // when the first one is drawn.
    game.link_mut().scene().settle().map_err(|e| e.to_string())?;
    let device_bytes = game.link_mut().scene().stats().map_err(|e| e.to_string())?.device_bytes;
    let opened_bytes = game.link().sent_bytes();
    // A pile of small crates beside the course, as one batch: each a body
    // that falls and comes to rest, and a row the worker draws.
    let crates = match options.get("--crates") {
        None => 0,
        Some(n) => n.parse::<u32>().ok().filter(|n| (1..=10_000).contains(n)).ok_or("--crates takes 1 to 10000")?,
    };
    if crates != 0 {
        let like = game.named("crate-a").ok_or("the level has no crate-a to pile up")?;
        let model = index.models.iter().find(|m| m.name == "crate-a").ok_or("the level has no crate-a to pile up")?;
        let scale = Vec3::from(model.scale) * 0.4;
        let step = scale.max_element() * 2.6;
        let rows: Vec<_> = (0..crates)
            .map(|i| {
                let (x, z, layer) = ((i % 8) as f32, (i / 8 % 8) as f32, (i / 64) as f32);
                let at = Transform {
                    translation: Vec3::new(2.0 + step * x, 1.0 + step * layer, -7.0 + step * z),
                    rotation: Quat::from_rotation_y(i as f32 * 0.5),
                    scale,
                };
                (at, [255 - (i * 29 % 120) as u8, 200 - (i * 53 % 150) as u8, 120 + (i * 17 % 100) as u8])
            })
            .collect();
        game.batch(like, &rows, Some((ludus::index::Body::Dynamic, model.shape))).map_err(|e| e.to_string())?;
        println!("crates {crates}");
    }

    // The waver, where the level has one, sways from the first step on.
    let waver = game.named("waver").filter(|e| game.app.world().get::<Rig>(*e).is_some());
    if let Some(waver) = waver {
        let assets = bundle.join("assets");
        let clips = ludus::anim::Clips::load(&index, |hash| {
            let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
            read(&assets.join(name))
        })?;
        let wave = game.app.world().get::<Rig>(waver).and_then(|rig| clips.get(rig, "wave"));
        let wave = wave.ok_or("the level has a waver and no clip `wave` for it")?;
        let mut animator = Animator::default();
        animator.play(wave, true);
        game.app.world_mut().entity_mut(waver).insert(animator);
        println!("waver 1");
    }

    // The walker, where the level has one, stands from the first step on.
    let walker = game.named("walker").filter(|e| game.app.world().get::<Rig>(*e).is_some());
    if let Some(walker) = walker {
        let made = game.app.world().get::<Rig>(walker).and_then(walker_of);
        let made = made.ok_or("the level's walker has not the joints it stands and falls by")?;
        game.app.world_mut().entity_mut(walker).insert(made);
        println!("walker 1");
    }

    // The level's point lights and spots, and how many cast shadows.
    if !index.lights.is_empty() {
        println!("lights {}", index.lights.len());
        println!("shadowed {}", index.lights.iter().filter(|light| light.shadow == 1).count());
    }

    // What the level has drawn by a stage of the title's own.
    if !index.looks.is_empty() {
        println!("looks {}", index.looks.len());
    }

    // The fountain, where the level has one, sprays from the first step on.
    let fountain = game.named("fountain").and_then(|e| game.transform(e));
    if let Some(basin) = fountain {
        let water = EmitterParams {
            // The spray's Transform says where and which way.
            origin: [0.0; 3],
            age: 0.0,
            rate: 90.0,
            lifetime: 1.5,
            direction: [0.0, 1.0, 0.0],
            spread: 0.2,
            speed: [3.5, 4.5],
            gravity: [0.0, -6.0, 0.0],
            size: [0.08, 0.25],
            colour: [[0.5, 0.7, 1.0, 0.9], [0.2, 0.3, 0.8, 0.0]],
            texture: 0,
            blend: BLEND_ADD,
            soft: true,
            seed: 1,
            ceiling: 135,
        };
        let at = Transform::from_translation(basin.translation + Vec3::new(0.0, 0.15, 0.0));
        game.emitter(at, water, None).map_err(|e| e.to_string())?;
        println!("fountain 1");
    }

    let ball = game.named("ball");
    // Where the level puts the ball: a restart goes back here.
    let start = ball.and_then(|ball| game.transform(ball)).map(|t| t.translation);
    // Sound: a mixer pumped once a frame, and the knock.
    let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut mixer = match options.get("--sound").copied() {
        None => None,
        Some("system") => match ludus::sound::System::open("Ludus yard") {
            Ok(system) => {
                println!("sound system");
                Some(ludus::sound::Mixer::new(Box::new(system)))
            }
            Err(e) => {
                println!("sound none");
                eprintln!("ludus-yard: no sound: {e}");
                None
            }
        },
        Some(_) => Some(ludus::sound::Mixer::new(Box::new(ludus::sound::Capture {
            rate: 48_000,
            per_pump: 800,
            frames: heard.clone(),
        }))),
    };
    let knock = ludus::sound::Clip::struck(180.0, 0.25).ok_or("the knock is not a sound")?;
    let (mut speed, mut knocks) = (Vec3::ZERO, 0u64);
    // The save: where the ball lay when the last play ended. A game with
    // nowhere to save plays without; a damaged save is said and left alone
    // until the next one replaces it.
    let saves = match options.get("--saves").copied() {
        None => None,
        Some("home") => ludus::save::Saves::of_this_game(),
        Some(dir) => Some(ludus::save::Saves::at(dir)),
    };
    if let (Some(saves), Some(ball)) = (saves.as_ref(), ball) {
        match saves.read(SAVE).map(|save| save.map(|bytes| ball_from(&bytes))) {
            Ok(None) => println!("save none"),
            Ok(Some(Some(at))) => {
                game.place(ball, at);
                println!("restored ball {:.4} {:.4} {:.4}", at.x, at.y, at.z);
            }
            Ok(Some(None)) => eprintln!("ludus-yard: the save is not a ball's place; starting afresh"),
            Err(e) => eprintln!("ludus-yard: save: {e}; starting afresh"),
        }
    }
    // The course: from the first step a direction is held until the ball
    // is on the goal. A level with no goal has no clock.
    let goal = game.named("goal").and_then(|goal| game.transform(goal)).map(|t| t.translation);
    let chime = ludus::sound::Clip::struck(660.0, 0.4).ok_or("the chime is not a sound")?;
    let (mut began, mut reached): (Option<u64>, Option<u64>) = (None, None);
    let mut fallen: Option<u64> = None;
    let (mut action_was, mut restarts) = (false, 0u64);
    let mut best = saves.as_ref().and_then(|saves| saves.read(BEST).ok().flatten()).and_then(|b| best_from(&b));
    let last = frames.or_else(|| changes.keys().next_back().copied()).unwrap_or(0);
    let pace = std::time::Duration::from_secs_f64(1.0 / ludus::TICK_RATE);
    let mut player = Player::default();
    if window.is_some() {
        let picture = game.listen().map_err(|e| e.to_string())?;
        eprintln!("ludus-yard: input over the scene: {picture:?}");
    }
    for frame in 0..last {
        if holds.contains(&frame) {
            let mut announce = true;
            while hold(frame, announce)? {
                announce = false;
                // The gate has pressed a key at the compositor and wants
                // to know it is here before the play goes on: a slow
                // compositor must not decide how far the ball rolls.
                let window = window.as_mut().ok_or("hold: there is no window for a key to reach")?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                let mut seen = false;
                while !seen {
                    let (downs, clicks, _) = look(&mut player, &mut game, window)?;
                    say_clicked(&mut game, &clicks)?;
                    seen = downs > 0;
                    if !seen {
                        if std::time::Instant::now() >= deadline {
                            return Err("hold: no key reached the window".into());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
                println!("seen key");
            }
        }
        if let Some(ms) = pauses.get(&frame) {
            println!("pausing {frame}");
            std::thread::sleep(std::time::Duration::from_millis(*ms));
        }
        for (press, button) in changes.get(&frame).into_iter().flatten() {
            if *press {
                game.input().press(*button);
            } else {
                game.input().release(*button);
            }
        }
        // The player's keys, where the game has a window: they add to
        // whatever a script holds.
        if let Some(window) = window.as_mut() {
            let (_, clicks, closed) = look(&mut player, &mut game, window)?;
            if closed {
                break;
            }
            say_clicked(&mut game, &clicks)?;
            // A worker that is gone cannot be drawn to; limend says so.
            if let Some(parent) = limend.as_mut() {
                use limen::proto::ParentEvent;
                while let Some(event) = parent.poll(std::time::Duration::ZERO).map_err(|e| format!("limend: {e:?}"))? {
                    if matches!(event, ParentEvent::ChildLost { .. } | ParentEvent::Detached { .. }) {
                        return Err("the scene worker is gone".into());
                    }
                }
            }
            // The heads-up line: where the ball is, to a tenth, twice a second.
            if frame % 30 == 0 {
                if let Some(at) = ball.and_then(|ball| game.transform(ball)) {
                    // Then the course clock, in seconds, and the best time.
                    let seconds = |steps: u64| steps as f64 / ludus::TICK_RATE;
                    let time = match (reached, began) {
                        (Some(steps), _) => format!("   done {:.1} s", seconds(steps)),
                        (None, Some(from)) => format!("   time {:.1} s", seconds(frame - from)),
                        (None, None) => String::new(),
                    };
                    let kept = best.map_or(String::new(), |steps| format!("   best {:.1} s", seconds(steps)));
                    window.line(&format!("Ludus yard   ball {:+.1} m{time}{kept}", at.translation.x))?;
                }
            }
        }
        // The action button starts the course again: the ball back where
        // the level put it, at rest, and the clock unstarted. It acts once
        // a press, however long it is held.
        let action = game.input().held(Button::ACTION);
        if action && !action_was {
            if let (Some(ball), Some(start)) = (ball, start) {
                game.place(ball, start);
                (began, reached) = (None, None);
                // The walker stands again, as its skin rests.
                if let Some(mut walker) = walker.and_then(|walker| game.app.world_mut().get_entity_mut(walker).ok()) {
                    walker.remove::<Limp>();
                    if let Some(mut rig) = walker.get_mut::<Rig>() {
                        rig.joints = (0..rig.joints.len()).filter_map(|at| rig.rest(at)).collect();
                    }
                }
                restarts += 1;
            }
        }
        action_was = action;
        if began.is_none() && [Button::LEFT, Button::RIGHT, Button::UP, Button::DOWN].iter().any(|b| game.input().held(*b)) {
            began = Some(frame);
        }
        game.frame()?;
        if let (Some(walker), Some(ball)) = (walker, ball) {
            fallen = fell(&mut game, walker, ball).then_some(frame).or(fallen);
        }
        if let (Some(goal), Some(from), None) = (goal, began, reached) {
            let at = ball.and_then(|ball| game.transform(ball)).map(|t| t.translation);
            if at.is_some_and(|at| Vec3::new(at.x - goal.x, 0.0, at.z - goal.z).length() <= GOAL_REACH) {
                reached = Some(frame + 1 - from);
                best = Some(best.map_or(frame + 1 - from, |best| best.min(frame + 1 - from)));
                if let Some(mixer) = mixer.as_mut() {
                    mixer.play(&chime, 0.5);
                }
            }
        }
        if let Some(mixer) = mixer.as_mut() {
            // A change of more than a metre a second in one step is a
            // knock, louder the harder it was.
            let now = ball.and_then(|ball| game.velocity(ball)).unwrap_or(Vec3::ZERO);
            let change = (now - speed).length();
            if change > KNOCK {
                mixer.play(&knock, change / (8.0 * KNOCK));
                knocks += 1;
            }
            speed = now;
            mixer.pump();
        }
        if clock == Clock::Wall {
            std::thread::sleep(pace);
        }
    }

    let mut names: Vec<(String, Entity)> = Vec::new();
    {
        let world = game.app.world_mut();
        let mut query = world.query::<(Entity, &Name)>();
        names.extend(query.iter(world).map(|(e, n)| (n.as_str().to_owned(), e)));
    }
    names.sort();
    for (name, entity) in &names {
        if let Some(t) = game.transform(*entity) {
            println!("at {name} {:.4} {:.4} {:.4}", t.translation.x, t.translation.y, t.translation.z);
        }
    }
    // Each of the walker's joints, where it is in the world.
    if let Some((walker, at)) = walker.and_then(|walker| Some((walker, game.transform(walker)?))) {
        if let Some(rig) = game.app.world().get::<Rig>(walker) {
            for (joint, held) in rig.skin().joints.iter().enumerate() {
                if let Some(place) = rig.place(joint) {
                    let at = (at.to_matrix() * place).w_axis;
                    println!("at {} {:.4} {:.4} {:.4}", held.name, at.x, at.y, at.z);
                }
            }
        }
    }
    if let Some(step) = fallen {
        println!("fallen {step}");
    }
    if let Some(view) = game.app.world().get_resource::<View>() {
        println!("view {:.4} {:.4} {:.4}", view.origin.x, view.origin.y, view.origin.z);
    }
    if let (Some(saves), Some(at)) = (saves.as_ref(), ball.and_then(|ball| game.transform(ball))) {
        let at = at.translation;
        saves.write(SAVE, format!("ball {} {} {}\n", at.x, at.y, at.z).as_bytes()).map_err(|e| format!("save: {e}"))?;
        println!("saved ball {:.4} {:.4} {:.4}", at.x, at.y, at.z);
    }
    if restarts != 0 {
        println!("restarts {restarts}");
    }
    if goal.is_some() {
        match reached {
            Some(steps) => println!("goal {steps}"),
            None => println!("goal-missed 1"),
        }
    }
    // The best time is kept only by a play that beat it, so a damaged or
    // missing one is replaced by the next play that reaches the goal.
    if let (Some(saves), Some(best)) = (saves.as_ref(), best) {
        let before = match saves.read(BEST) {
            Ok(kept) => kept.and_then(|bytes| best_from(&bytes)),
            Err(e) => {
                eprintln!("ludus-yard: best time: {e}; starting afresh");
                None
            }
        };
        if before.is_none_or(|kept| best < kept) {
            saves.write(BEST, format!("steps {best}\n").as_bytes()).map_err(|e| format!("save: {e}"))?;
        }
        if reached.is_some() || before.is_some_and(|kept| best < kept) {
            println!("best {}", before.map_or(best, |kept| kept.min(best)));
        }
    }
    if let Some(mixer) = mixer.as_ref() {
        println!("knocks {knocks}");
        println!("sound-frames {}", mixer.written);
    }
    if let Some(path) = options.get("--sound").filter(|p| **p != "system") {
        let kept = heard.lock().map_err(|_| "the sound was lost".to_string())?;
        let bytes: Vec<u8> = kept.iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))?;
    }
    let (commits, placements, sent) = (game.link().commits, game.link().placements, game.link().sent_bytes());
    let stats = game.link_mut().scene().stats().map_err(|e| e.to_string())?;
    println!("frames {last}");
    println!("commits {commits}");
    println!("placements {placements}");
    if crates != 0 {
        println!("rows {}", game.link().rows);
    }
    if waver.or(walker).is_some() {
        println!("joints {}", game.link().joints);
    }
    if fountain.is_some() {
        println!("sprays {}", game.link().sprays);
    }
    println!("level-bytes {opened_bytes}");
    println!("move-bytes {}", sent - opened_bytes);
    println!("device-bytes-at-open {device_bytes}");
    println!("device-bytes-at-end {}", stats.device_bytes);
    let split = game.link_mut().scene().frame_split().map_err(|e| e.to_string())?;
    for (name, times) in [("frame-us", split.whole), ("draw-us", split.drawing), ("show-us", split.showing)] {
        println!("{name} {} {} {} {} {}", times.frames, times.median, times.p95, times.p99, times.longest);
    }
    let (presented, shown) = game.quit().map_err(|e| e.to_string())?;
    println!("presented {presented}");
    println!("shown {shown}");
    if let Some(worker) = worker.as_mut() {
        let status = worker.wait().map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("the worker ended with {status}"));
        }
    }
    Ok(())
}

/// Let a standing walker fall if the ball is near, taking up half of the
/// ball's speed: whether it did.
fn fell(game: &mut Game, walker: Entity, ball: Entity) -> bool {
    let (Some(ball_at), Some(at), Some(speed)) = (game.transform(ball), game.transform(walker), game.velocity(ball)) else {
        return false;
    };
    let world = game.app.world_mut();
    let limp = world.resource_scope(|world, mut physics: Mut<Physics>| {
        let walker = world.get_entity(walker).ok().filter(|walker| !walker.contains::<Limp>())?;
        let (rig, ragdoll) = (walker.get::<Rig>()?, walker.get::<Ragdoll>()?);
        let hips = at.transform_point(rig.place(rig.joint("walker-hips")?)?.w_axis.truncate());
        let near = (hips - ball_at.translation).with_y(0.0).length() < FELLS;
        near.then(|| ragdoll.fall(&mut physics, rig, &at, speed * 0.5, None)).flatten()
    });
    let fell = limp.is_some();
    if let Some(limp) = limp {
        world.entity_mut(walker).insert(limp);
    }
    fell
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ludus-yard: {e}");
            ExitCode::FAILURE
        }
    }
}
