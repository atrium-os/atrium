//! Lamplighter played: its level, cooked, with its own rules, against a
//! real worker in this process, by a pilot who has only the stick and the
//! two buttons. Needs `sh ludus-render/shaders/build.sh`, a Vulkan
//! adapter, and `ludus-cook` named in LUDUS_COOK. With LUDUS_EVIDENCE it
//! draws larger and keeps pictures there.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fresco_3d::Assets;
use lamplighter::{rules, Course, State};
use ludus::prelude::*;
use ludus::save::Saves;
use ludus::{bevy_math::Mat4, Index};
use ludus_render::vulkan::Vulkan;
use ludus_render::worker::{serve, Config};
use ludus_render::Renderer;
use ludus_scene::Scene;

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("lamplighter-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Shown = Arc<Mutex<Vec<[f32; 4]>>>;

struct Play {
    game: Game,
    figure: Entity,
    shown: Shown,
    size: (u32, u32),
    keep: Option<PathBuf>,
    dir: Dir,
}

/// The game, with what `best` is the save of the best time from before.
fn open(name: &str, best: Option<&[u8]>) -> Play {
    let dir = Dir::new(name);
    let level = dir.0.join("level");
    let cooker = std::env::var_os("LUDUS_COOK").expect("LUDUS_COOK names ludus-cook");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("level.toml");
    let cook = Command::new(cooker).arg(source).arg(&level).output().unwrap();
    assert!(cook.status.success(), "{}", String::from_utf8_lossy(&cook.stderr));
    let index = Index::decode(&std::fs::read(level.join("scene.ludus")).unwrap()).unwrap();
    let assets = Assets::new(std::fs::File::open(level.join("assets")).unwrap().into());
    let keep = std::env::var_os("LUDUS_EVIDENCE").map(PathBuf::from);
    let size = if keep.is_some() { (800, 450) } else { (160, 90) };
    let shown = Shown::default();
    let last = shown.clone();
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    std::thread::spawn(move || {
        let files = ludus_render::ShaderFiles::read(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../ludus-render/shaders"))).unwrap();
        let mut renderer = Renderer::new(Vulkan::new(size.0, size.1).expect("a Vulkan adapter"), &files.shaders(), 1024).unwrap();
        let config = Config { token: [7; 16], generation: 1, grant: 1 << 26, assets: Some(assets) };
        serve(theirs, config, &mut renderer, |_, frame| {
            last.lock().unwrap().clone_from(&frame.colour);
            Ok(())
        })
        .unwrap();
    });
    let mut game = Game::open(Scene::connect(ours).unwrap(), &index, Clock::Stepped).unwrap();
    game.app.insert_resource(Clips::of_level(&index, &level.join("assets")).unwrap());
    let saves = Saves::at(dir.0.join("saves"));
    if let Some(best) = best {
        saves.write("best", best).unwrap();
    }
    rules(&mut game, Some(saves)).unwrap();
    let figure = game.named("lamplighter/body").unwrap();
    Play { game, figure, shown, size, keep, dir }
}

impl Play {
    fn frames(&mut self, frames: u32) {
        for _ in 0..frames {
            self.game.frame().unwrap();
        }
    }
    fn course(&self) -> &Course {
        self.game.app.world().resource::<Course>()
    }
    fn walker(&self) -> &Walker {
        self.game.app.world().get::<Walker>(self.figure).unwrap()
    }
    fn feet(&self) -> Vec3 {
        self.walker().feet()
    }
    /// Where joint `name` is drawn.
    fn joint(&mut self, name: &str) -> Mat4 {
        let rig = self.game.app.world().get::<Rig>(self.figure).unwrap();
        let place = rig.place(rig.joint(name).unwrap()).unwrap();
        self.game.transform(self.figure).unwrap().to_matrix() * place
    }
    /// They run nose first, and their knees bend forward.
    fn runs_forward(&mut self) {
        let way = self.walker().velocity().with_y(0.0).normalize();
        let nose = self.joint("head").transform_vector3(Vec3::Z).with_y(0.0).normalize();
        assert!(nose.dot(way) > 0.8, "they look along {nose} and run along {way}");
        for side in ["l", "r"] {
            let [hip, knee, ankle] = ["hip", "knee", "ankle"].map(|j| self.joint(&format!("{j}.{side}")).w_axis.truncate());
            let bend = (knee - (hip + ankle) / 2.0).dot(way);
            assert!(bend > -0.02, "a knee bends {bend} against the way they run");
        }
    }
    fn line(&self) -> &str {
        &self.game.app.world().resource::<Headline>().0
    }
    fn limp(&self) -> bool {
        self.game.app.world().get::<Limp>(self.figure).is_some()
    }
    fn at(&mut self, name: &str) -> Vec3 {
        let entity = self.game.named(name).unwrap();
        self.game.transform(entity).unwrap().translation
    }
    /// Which of the level's lights shine.
    fn shining(&mut self) -> usize {
        let world = self.game.app.world_mut();
        let mut shines = world.query::<&Shine>();
        shines.iter(world).filter(|shine| shine.light.power != [0.0; 3]).count()
    }

    fn picture(&mut self, name: &str) {
        let Some(keep) = &self.keep else { return };
        std::thread::sleep(Duration::from_millis(1500));
        let mut out = format!("P6 {} {} 255\n", self.size.0, self.size.1).into_bytes();
        for pixel in self.shown.lock().unwrap().iter() {
            out.extend(pixel[..3].iter().map(|v| (v.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0) as u8));
        }
        std::fs::write(keep.join(format!("{name}.ppm")), out).unwrap();
    }

    /// Go to a place and stand on the ground there, jumping after `run`
    /// metres if that is any. False if the way ended in a fall.
    fn go(&mut self, x: f32, z: f32, run: f32) -> bool {
        let from = self.feet();
        let mut jumps = run > 0.0;
        let mut ran = 0;
        for frame in 0..900 {
            // A third of a second is enough to turn round in.
            ran = if self.walker().grounded() && self.walker().velocity().length() > 2.0 { ran + 1 } else { 0 };
            if ran > 20 {
                self.runs_forward();
            }
            let off = Vec2::new(x, z) - Vec2::new(self.feet().x, self.feet().z);
            if self.walker().grounded() && off.length() < 0.3 && frame > 2 {
                self.game.input().set_stick(Vec2::ZERO);
                return true;
            }
            self.game.input().set_stick(off / 0.5);
            if jumps && self.feet().distance(from) >= run {
                self.game.input().press(Button::ACTION);
                jumps = false;
            }
            self.frames(1);
            self.game.input().release(Button::ACTION);
            if matches!(self.course().state, State::Lies(_)) {
                self.game.input().set_stick(Vec2::ZERO);
                return false;
            }
            if matches!(self.course().state, State::Home(_)) {
                self.game.input().set_stick(Vec2::ZERO);
                return true;
            }
        }
        panic!("{} never came to {x} {z}: {:?}", self.feet(), self.course().state);
    }

    /// The part of the way from one lantern to the next, again after every
    /// fall. The way starts wherever the lamplighter stands up.
    fn part(&mut self, way: &[(f32, f32, f32)]) {
        for _ in 0..8 {
            if way.iter().all(|&(x, z, run)| self.go(x, z, run)) {
                return;
            }
            self.frames(20);
            self.picture("fall");
            self.up();
        }
        panic!("eight falls on the way to {:?}", way.last());
    }
    /// Lie until they stand again.
    fn up(&mut self) {
        for _ in 0..200 {
            if self.course().state == State::Plays {
                return;
            }
            self.frames(1);
        }
        panic!("they do not stand up");
    }
}

/// From lantern to lantern, and home: x, z, and the run before the jump.
const WAY: [&[(f32, f32, f32)]; 6] = [
    &[(2.3, -1.6, 0.0)],
    &[
        (0.0, -2.8, 0.0),
        (0.0, -4.5, 0.0),
        (1.9, -5.1, 0.0),
        (0.6, -8.3, 0.8),
        (0.6, -7.8, 0.0),
        (-0.6, -11.6, 1.3),
        (-0.4, -11.1, 0.0),
        (-0.4, -14.9, 1.2),
        (-2.3, -16.2, 0.0),
    ],
    &[(0.0, -20.0, 0.0), (0.0, -34.8, 0.0), (1.6, -36.4, 0.0)],
    &[(0.0, -41.0, 0.0), (0.0, -48.0, 0.0), (3.3, -48.0, 0.6)],
    &[(3.6, -48.5, 0.0), (0.3, -48.5, 0.8), (0.0, -53.5, 0.0), (0.0, -58.5, 0.0), (-2.2, -60.2, 0.0)],
    &[(0.0, -62.0, 0.0), (0.0, -63.6, 0.0), (0.0, -67.0, 0.0)],
];

#[test]
fn it_is_played_from_the_first_lantern_to_the_gate() {
    let mut play = open("whole", None);
    play.frames(60);
    // Nothing is lit, the clock waits and the line says what to do.
    assert_eq!((play.course().state, play.course().ticks, play.course().lanterns()), (State::Waits, 0, 5));
    assert_eq!(play.shining(), 0);
    assert!(play.line().starts_with("Light the 5 lanterns"), "{}", play.line());
    play.picture("0-start");

    // The gate stands in the way until they are all lit.
    let closed = play.at("bars");
    for (n, way) in WAY.iter().enumerate() {
        if n == 5 {
            play.frames(90);
            assert!(play.at("bars").y < closed.y - 2.5, "the gate is open");
        } else {
            assert_eq!((play.course().lanterns_lit(), play.at("bars")), (n, closed));
        }
        play.part(way);
        if n < 5 {
            assert_eq!(play.course().lanterns_lit(), n + 1, "at {}", play.feet());
            play.frames(1);
            assert_eq!(play.shining(), n + 1);
            let (post, flame) = (play.at(&format!("lantern-{}", n + 1)), play.at(&format!("flame-{}", n + 1)));
            assert!(flame.distance(post) < 2.0, "the flame is in its lantern: {flame}");
            play.frames(30);
            play.picture(&format!("{}-lantern", n + 1));
        }
    }
    assert_eq!(play.course().state, State::Home(true));
    let ticks = play.course().ticks;
    assert_eq!(play.course().best, Some(ticks));
    play.frames(30);
    assert_eq!(play.course().ticks, ticks, "the clock has stopped");
    assert!(play.line().starts_with("Home in"), "{}", play.line());
    play.picture("6-home");
    let kept = Saves::at(play.dir.0.join("saves")).read("best").unwrap();
    assert_eq!(kept.as_deref(), Some(&ticks.to_le_bytes()[..]));

    // Again: all is as it was, but for the best time.
    play.game.input().press(Button::AGAIN);
    play.frames(1);
    play.game.input().release(Button::AGAIN);
    play.frames(60);
    assert_eq!((play.course().state, play.course().lanterns_lit(), play.course().best), (State::Waits, 0, Some(ticks)));
    assert_eq!((play.shining(), play.at("bars")), (0, closed));
    assert!(play.feet().distance(Vec3::new(0.0, 0.0, 3.0)) < 0.1, "{}", play.feet());
    assert!(play.at("crate-1").distance(Vec3::new(-0.38, 0.37, -4.5)) < 0.1);
    play.game.quit().unwrap();
}

#[test]
fn the_water_costs_time_and_leads_back_to_the_last_lantern() {
    // A better time than this play will have, kept from before.
    let mut play = open("falls", Some(&90u32.to_le_bytes()));
    play.frames(30);
    assert!(play.line().ends_with("best 0:01.5"), "{}", play.line());
    let start = play.feet();

    // Off the side of the isle, before any lantern is lit.
    let sink = |play: &mut Play| {
        assert!(!play.go(9.0, -1.6, 0.0), "the water does not carry");
        assert!(play.limp() && play.feet().y < -1.0, "{}", play.feet());
        let ticks = play.course().ticks;
        // The body goes on down by itself, and the clock goes on.
        let rig = |play: &Play| play.game.app.world().get::<Rig>(play.figure).unwrap().joints.clone();
        let was = rig(play);
        play.frames(20);
        assert!(play.limp() && rig(play) != was);
        assert_eq!(play.course().ticks, ticks + 20);
    };
    sink(&mut play);
    play.picture("7-in-the-water");
    play.up();
    play.frames(2);
    assert!(!play.limp() && play.feet().distance(start) < 0.05, "{}", play.feet());

    // With one lit, they stand up beside it.
    assert!(play.go(2.3, -1.6, 0.0));
    let lit = play.feet();
    sink(&mut play);
    play.up();
    play.frames(2);
    assert!(play.feet().distance(lit) < 1.0, "{} and not {lit}", play.feet());
    assert_eq!((play.course().falls, play.course().lanterns_lit(), play.shining()), (2, 1, 1));

    // A jump is one jump, however long the button is held.
    play.frames(30);
    play.game.input().press(Button::ACTION);
    let mut leaps = 0;
    for _ in 0..180 {
        let stood = play.walker().grounded();
        play.frames(1);
        leaps += u32::from(stood && !play.walker().grounded());
    }
    play.game.input().release(Button::ACTION);
    assert_eq!(leaps, 1);

    // Again, from the bottom of the sea.
    sink(&mut play);
    play.game.input().press(Button::AGAIN);
    play.frames(2);
    play.game.input().release(Button::AGAIN);
    play.frames(30);
    assert!(!play.limp() && play.feet().distance(start) < 0.05, "{}", play.feet());
    assert_eq!((play.course().state, play.course().ticks, play.course().falls, play.shining()), (State::Waits, 0, 0, 0));
    assert_eq!(play.course().best, Some(90));
    play.game.quit().unwrap();
}

#[test]
fn a_best_time_that_is_none_is_not_believed() {
    for (name, best) in [("short", &[1u8, 2][..]), ("nought", &[0; 4]), ("endless", &[0xff; 4])] {
        let play = open(name, Some(best));
        assert_eq!(play.course().best, None, "{name}");
        play.game.quit().unwrap();
    }
}

/// What the player hears of a run over the first field: a step for every
/// step, and each of them loud enough to be one.
#[test]
fn their_steps_are_heard() {
    let mut play = open("steps", None);
    play.frames(60);
    let kept = Arc::new(Mutex::new(Vec::new()));
    let output = ludus::sound::Capture { rate: 48_000, per_pump: 800, frames: kept.clone() };
    let mut mixer = ludus::sound::Mixer::new(Box::new(output));
    let mut steps = 0;
    play.game.input().set_stick(Vec2::new(0.6, -0.8));
    for _ in 0..90 {
        play.frames(1);
        for (clip, gain) in play.game.app.world_mut().resource_mut::<ludus::prelude::Sounds>().take() {
            mixer.play(&clip, gain);
            steps += 1;
        }
        mixer.pump();
    }
    let ran = play.feet().distance(Vec3::new(0.0, play.feet().y, 3.0));
    let peak = kept.lock().unwrap().iter().fold(0.0f32, |most, s| most.max(s.abs()));
    eprintln!("ran {ran} m, {steps} sounds, peak {peak}");
    assert!((3..12).contains(&steps) && peak > 0.03);
}
