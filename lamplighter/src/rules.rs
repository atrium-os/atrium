//! The rules. A lantern is lit by going near it; the gate opens when all
//! are; behind it the lamplighter is home. The water and a boulder fell
//! them, and they stand up where they were when they lit the last lantern.
//! The clock runs from the first step they take.

use ludus::prelude::*;
use ludus::save::Saves;
use ludus::walk::Build;
use ludus::Body;

use crate::{figure, sounds::Made};

/// How far a thing that is not to be seen is put under its place.
const AWAY: Vec3 = Vec3::new(0.0, -100.0, 0.0);
/// How high over a lantern's foot its flame is, and its light, in metres.
const FLAME: f32 = 1.64;
const LAMP: f32 = 1.75;
/// How long the gate's bars take to go down, in seconds, and how far.
const OPENS: f32 = 1.2;
const DEPTH: f32 = 2.7;
/// The longest time that is kept as the best, in steps: a day.
const LONGEST: u32 = 24 * 3600 * 60;
const BEST: &str = "best";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    /// Nobody has moved yet.
    Waits,
    Plays,
    /// On the ground, and for how many steps still.
    Lies(u32),
    /// Through the gate. Was it the best time?
    Home(bool),
}

struct Lantern {
    at: Vec3,
    flame: Entity,
    flame_at: Vec3,
    shine: Entity,
    power: [f32; 3],
    lit: bool,
}

/// How the game stands.
#[derive(Resource)]
pub struct Course {
    pub state: State,
    /// Steps since the first move.
    pub ticks: u32,
    pub best: Option<u32>,
    pub falls: u32,
    figure: Entity,
    start: Vec3,
    /// Where they stand up, and whether that is to be the next place they
    /// stand at, since a lantern has just been lit.
    back: Vec3,
    mark: bool,
    lanterns: Vec<Lantern>,
    /// How many were lit, in order; the next one's sound.
    lit: usize,
    crates: Vec<(Body, Transform)>,
    boulders: Vec<(Body, Transform)>,
    /// Which boulder comes next, and in how many steps.
    next: usize,
    due: u32,
    /// Where the way to a boulder's lane begins and ends, along z.
    slope: [f32; 2],
    bars: (Entity, Body, Vec3),
    /// How far the gate is open, from nought to one.
    open: f32,
    again: bool,
    jumped: bool,
    /// For how many steps still a jump asked for waits for the ground.
    leap: u32,
    saves: Option<Saves>,
}

impl Course {
    pub fn lanterns_lit(&self) -> usize {
        self.lit
    }
    pub fn lanterns(&self) -> usize {
        self.lanterns.len()
    }
}

/// Make the open level this game. The best time is read from `saves` and
/// kept there; without it, it lasts as long as the game.
pub fn rules(game: &mut Game, saves: Option<Saves>) -> Result<(), String> {
    // A level without what the rules read is refused here.
    for value in ["walk", "jump", "deep", "hurts", "lies", "boulders", "reach"] {
        game.values().number(value)?;
    }
    let figure = game.named("lamplighter/body").ok_or("the level has no lamplighter")?;
    let at = game.transform(figure).ok_or("the lamplighter stands nowhere")?;
    let world = game.app.world_mut();
    let clips = world.get_resource::<Clips>().ok_or("the level's movements were not read")?;
    let rig = world.get::<Rig>(figure).ok_or("the lamplighter has no skeleton")?.clone();
    let moves = figure::moves(clips, &rig)?;
    let (stance, ragdoll) = figure::body(&rig).ok_or("the lamplighter has not the joints they stand and fall by")?;
    let walker = {
        let mut physics = world.resource_mut::<Physics>();
        Walker::new(&mut physics, Build { quick_in_air: 6.0, ..Build::default() }, &at, Some(&rig), Vec3::Z)
    };
    let walker = walker.ok_or("the lamplighter cannot walk")?;
    let start = walker.feet();
    world.entity_mut(figure).insert((walker, moves, stance, ragdoll));

    let mut lanterns: Vec<Lantern> = Vec::new();
    while let Some(post) = game.named(&format!("lantern-{}", lanterns.len() + 1)) {
        let name = format!("flame-{}", lanterns.len() + 1);
        let flame = game.named(&name).ok_or(format!("the level has no {name}"))?;
        let at = game.transform(post).ok_or("a lantern stands nowhere")?.translation;
        // The flame and the light go where the lantern is, so that one
        // moved in the editor takes them along.
        let flame_at = at + Vec3::Y * FLAME;
        let world = game.app.world_mut();
        let mut shines = world.query::<(Entity, &mut Shine)>();
        let free = shines.iter_mut(world).filter(|(e, _)| lanterns.iter().all(|other| other.shine != *e));
        let far = |shine: &Shine| Vec3::from(shine.light.position).distance(flame_at);
        let nearest = free.min_by(|a, b| far(&a.1).total_cmp(&far(&b.1)));
        let (shine, mut light) = nearest.ok_or("the level has fewer lights than lanterns")?;
        light.light.position = (at + Vec3::Y * LAMP).into();
        let power = light.light.power;
        lanterns.push(Lantern { at, flame, flame_at, shine, power, lit: false });
    }
    if lanterns.is_empty() {
        return Err("the level has no lanterns".into());
    }
    let mut loose = |kind: &str| {
        let mut found = Vec::new();
        while let Some(entity) = game.named(&format!("{kind}-{}", found.len() + 1)) {
            let body = *game.app.world().get::<Body>(entity).ok_or(format!("a {kind} is no body"))?;
            found.push((body, game.transform(entity).ok_or(format!("a {kind} is nowhere"))?));
        }
        Ok::<_, String>(found)
    };
    let (crates, boulders) = (loose("crate")?, loose("boulder")?);
    let slope = match (game.named("isle-middle"), boulders.first()) {
        (Some(isle), Some((_, top))) => [game.transform(isle).ok_or("the isle is nowhere")?.translation.z + 4.5, top.translation.z + 2.5],
        _ => [f32::NEG_INFINITY; 2],
    };
    let bars = game.named("bars").ok_or("the level has no gate")?;
    let bars_at = game.transform(bars).ok_or("the gate is nowhere")?.translation;
    let bars_body = *game.app.world().get::<Body>(bars).ok_or("the gate's bars are no body")?;
    if game.app.world().get_resource::<View>().is_none() {
        return Err("the level has no view".into());
    }
    let made = Made::new(lanterns.len()).ok_or("a sound of the game is none")?;
    let best = saves.as_ref().and_then(|saves| {
        let kept = saves.read(BEST).map_err(|e| eprintln!("lamplighter: the best time: {e}")).ok()??;
        let ticks = u32::from_le_bytes(kept.try_into().ok()?);
        (1..=LONGEST).contains(&ticks).then_some(ticks)
    });

    game.app.insert_resource(made);
    game.app.insert_resource(Course {
        state: State::Waits, ticks: 0, best, falls: 0, figure, start, back: start, mark: false, lanterns, lit: 0, crates, boulders,
        next: 0, due: 0, slope, bars: (bars, bars_body, bars_at), open: 0.0, again: false, jumped: false, leap: 0, saves,
    });
    game.app.add_systems(FixedUpdate, (again, steer, boulders_come, lanterns_light, fall_and_stand, gate).chain().in_set(Simulate::Control));
    game.app.add_systems(FixedUpdate, (look, flames, say).chain().after(Simulate::Settle));
    Ok(())
}

fn steps(seconds: f64) -> u32 {
    (seconds.clamp(0.0, 3600.0) * ludus::TICK_RATE) as u32
}

/// Everything back where the level has it, on the key for it.
fn again(
    input: Res<Input>,
    mut course: ResMut<Course>,
    mut physics: ResMut<Physics>,
    mut walkers: Query<&mut Walker>,
    mut commands: Commands,
) {
    let held = input.held(Button::AGAIN);
    let was = std::mem::replace(&mut course.again, held);
    if !held || was {
        return;
    }
    let course = &mut *course;
    (course.state, course.ticks, course.falls, course.lit, course.open) = (State::Waits, 0, 0, 0, 0.0);
    (course.back, course.mark, course.next, course.due) = (course.start, false, 0, 0);
    for lantern in &mut course.lanterns {
        lantern.lit = false;
    }
    for (body, at) in course.crates.iter().chain(&course.boulders) {
        physics.put(*body, at);
    }
    commands.entity(course.figure).remove::<Limp>();
    if let Ok(mut walker) = walkers.get_mut(course.figure) {
        walker.stand(&mut physics, course.start);
    }
}

fn steer(
    input: Res<Input>,
    values: Res<Values>,
    time: Res<Time<Fixed>>,
    made: Res<Made>,
    mut sounds: ResMut<Sounds>,
    mut course: ResMut<Course>,
    mut walkers: Query<(&mut Walker, &mut Animator)>,
) -> Result {
    let Ok((mut walker, mut moves)) = walkers.get_mut(course.figure) else { return Ok(()) };
    let leaps = input.held(Button::ACTION);
    let was = std::mem::replace(&mut course.jumped, leaps);
    let pressed = leaps && !was;
    let may = matches!(course.state, State::Waits | State::Plays);
    let way = if may { input.way() } else { Vec2::ZERO };
    if course.state == State::Waits && (way != Vec2::ZERO || pressed) {
        course.state = State::Plays;
    }
    if course.state == State::Plays {
        course.ticks = course.ticks.saturating_add(1);
    }
    walker.wish = Vec3::new(way.x, 0.0, way.y) * values.number("walk")? as f32;
    // The walker took the last one if it is no longer there.
    if course.leap > 0 && walker.jump.is_none() {
        course.leap = 0;
        sounds.play(&made.leap, 0.5);
    }
    // One asked for shortly before the landing is kept for it.
    course.leap = if pressed { 8 } else { course.leap.saturating_sub(1) };
    walker.jump = (may && course.leap > 0).then_some(values.number("jump")? as f32);
    if figure::show(&walker, &mut moves, time.delta_secs()) {
        sounds.play(&made.step, 0.35);
    }
    Ok(())
}

/// While the lamplighter is on the way up, one boulder after another comes
/// down it.
fn boulders_come(values: Res<Values>, mut course: ResMut<Course>, mut physics: ResMut<Physics>, walkers: Query<&Walker>) -> Result {
    let Ok(walker) = walkers.get(course.figure) else { return Ok(()) };
    let [from, to] = course.slope;
    let z = walker.feet().z;
    course.due = course.due.saturating_sub(1);
    if course.state != State::Plays || !(to..from).contains(&z) || course.due > 0 {
        return Ok(());
    }
    let next = course.next % course.boulders.len();
    let (body, at) = course.boulders[next];
    physics.put(body, &at);
    if let Some(mass) = physics.mass(body) {
        physics.push(body, Vec3::Z * 3.0 * mass);
    }
    course.next = next + 1;
    course.due = steps(values.number("boulders")?).max(1);
    Ok(())
}

fn lanterns_light(
    values: Res<Values>,
    made: Res<Made>,
    mut sounds: ResMut<Sounds>,
    mut course: ResMut<Course>,
    walkers: Query<&Walker>,
) -> Result {
    let Ok(walker) = walkers.get(course.figure) else { return Ok(()) };
    if course.state != State::Plays {
        return Ok(());
    }
    let (reach, feet) = (values.number("reach")? as f32, walker.feet());
    let course = &mut *course;
    for lantern in &mut course.lanterns {
        let off = lantern.at - feet;
        if !lantern.lit && off.with_y(0.0).length() < reach && off.y.abs() < 1.5 {
            lantern.lit = true;
            if let Some(sound) = made.lit.get(course.lit) {
                sounds.play(sound, 0.7);
            }
            course.lit += 1;
            course.mark = true;
        }
    }
    if course.mark && walker.grounded() {
        (course.back, course.mark) = (feet, false);
    }
    if course.open == 0.0 && course.lit == course.lanterns.len() {
        course.open = f32::EPSILON;
        sounds.play(&made.gate, 0.8);
    }
    Ok(())
}

fn fall_and_stand(
    values: Res<Values>,
    made: Res<Made>,
    mut sounds: ResMut<Sounds>,
    mut course: ResMut<Course>,
    mut physics: ResMut<Physics>,
    mut walkers: Query<(&mut Walker, &Rig, &Ragdoll, &Transform)>,
    mut commands: Commands,
) -> Result {
    let Ok((mut walker, rig, ragdoll, at)) = walkers.get_mut(course.figure) else { return Ok(()) };
    match course.state {
        State::Plays => {
            let wet = walker.feet().y < values.number("deep")? as f32;
            let hurt = walker.struck().is_some_and(|speed| f64::from(speed) > values.number("hurts").unwrap_or(f64::MAX));
            if !wet && !hurt {
                return Ok(());
            }
            let thrown = walker.velocity() * 0.6 + if hurt { Vec3::new(0.0, 2.0, 2.5) } else { Vec3::ZERO };
            if let Some(limp) = ragdoll.fall(&mut physics, rig, at, thrown, Some(walker.body())) {
                commands.entity(course.figure).insert(limp);
            }
            sounds.play(if wet { &made.splash } else { &made.blow }, 0.9);
            course.state = State::Lies(steps(values.number("lies")?).max(1));
            course.falls += 1;
            course.mark = false;
        }
        // The clock goes on while they lie.
        State::Lies(left) => {
            course.ticks = course.ticks.saturating_add(1);
            course.state = State::Lies(left.saturating_sub(1));
            if left <= 1 {
                commands.entity(course.figure).remove::<Limp>();
                walker.stand(&mut physics, course.back);
                course.state = State::Plays;
            }
        }
        State::Waits | State::Home(_) => {}
    }
    Ok(())
}

/// The bars go down once every lantern is lit; behind them is home.
fn gate(
    time: Res<Time<Fixed>>,
    made: Res<Made>,
    mut sounds: ResMut<Sounds>,
    mut course: ResMut<Course>,
    mut physics: ResMut<Physics>,
    walkers: Query<&Walker>,
    mut places: Query<&mut Transform>,
) {
    let course = &mut *course;
    let (bars, body, closed) = course.bars;
    if course.open > 0.0 {
        course.open = (course.open + time.delta_secs() / OPENS).min(1.0);
    }
    let now = closed - Vec3::Y * DEPTH * course.open;
    if let Ok(mut at) = places.get_mut(bars) {
        if at.translation != now {
            at.translation = now;
            physics.place(body, now);
        }
    }
    let Ok(walker) = walkers.get(course.figure) else { return };
    let past = walker.feet() - closed;
    if course.state == State::Plays && course.open >= 1.0 && past.z < -0.6 && past.x.abs() < 3.0 && past.y > -0.5 {
        let best = course.best.is_none_or(|best| course.ticks < best) && course.ticks <= LONGEST;
        course.state = State::Home(best);
        sounds.play(&made.home, 0.9);
        if best {
            course.best = Some(course.ticks);
            if let Some(Err(e)) = course.saves.as_ref().map(|saves| saves.write(BEST, &course.ticks.to_le_bytes())) {
                eprintln!("lamplighter: the best time is not kept: {e}");
            }
        }
    }
}

/// The view stays behind the lamplighter, always turned the same way, so
/// that up on the stick is always the way on.
fn look(time: Res<Time<Fixed>>, course: Res<Course>, walkers: Query<&Walker>, mut view: ResMut<View>) {
    let Ok(walker) = walkers.get(course.figure) else { return };
    // It stays over the water when they sink.
    let feet = walker.feet().max(Vec3::new(f32::MIN, -0.5, f32::MIN));
    let wanted = feet + Vec3::new(0.0, 3.9, 7.4);
    let near = 1.0 - (-5.0 * time.delta_secs()).exp();
    let eye = if view.origin.distance(wanted) > 25.0 { wanted } else { view.origin + (wanted - view.origin) * near };
    let next = view.looking_at(eye, eye + Vec3::new(0.0, -3.1, -9.2));
    if *view != next {
        *view = next;
    }
}

/// A lit lantern has its flame and its light, which flicker; one that is
/// not has neither.
fn flames(time: Res<Time<Fixed>>, course: Res<Course>, mut flames: Query<(&mut Transform, &mut Morph)>, mut shines: Query<&mut Shine>) {
    let t = time.elapsed_secs();
    for (n, lantern) in course.lanterns.iter().enumerate() {
        let own = n as f32 * 1.7;
        let flicker = 0.5 + 0.3 * (t * 9.1 + own).sin() + 0.2 * (t * 23.3 + own).sin();
        if let Ok((mut at, mut morph)) = flames.get_mut(lantern.flame) {
            let place = if lantern.lit { lantern.flame_at } else { lantern.flame_at + AWAY };
            if at.translation != place {
                at.translation = place;
            }
            if lantern.lit {
                morph.weigh("tall", flicker);
                morph.weigh("lean", (t * 3.7 + own).sin());
            }
        }
        if let Ok(mut shine) = shines.get_mut(lantern.shine) {
            let power = if lantern.lit { lantern.power.map(|p| p * (0.88 + 0.24 * flicker)) } else { [0.0; 3] };
            if shine.light.power != power {
                shine.light.power = power;
            }
        }
    }
}

/// Minutes, seconds and tenths.
fn clock(ticks: u32) -> String {
    let tenths = ticks / 6;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

fn say(course: Res<Course>, controls: Res<Controls>, mut line: ResMut<Headline>) {
    let (jump, again) = (controls.key(Button::ACTION), controls.key(Button::AGAIN));
    let best = course.best.map_or(String::new(), |best| format!("   best {}", clock(best)));
    let now = match course.state {
        State::Waits => format!("Light the {} lanterns and go home through the gate. {jump} jumps.{best}", course.lanterns.len()),
        State::Plays | State::Lies(_) if course.lit == course.lanterns.len() => format!("The gate is open   {}{best}", clock(course.ticks)),
        State::Plays | State::Lies(_) => format!("Lanterns {} of {}   {}{best}", course.lit, course.lanterns.len(), clock(course.ticks)),
        State::Home(true) => format!("Home in {}, the best yet. {again} starts again.", clock(course.ticks)),
        State::Home(false) => format!("Home in {}. {again} starts again.{best}", clock(course.ticks)),
    };
    if line.0 != now {
        line.0 = now;
    }
}
