//! A figure that walks (docs/spec/ludus.md §9.48): an upright capsule that
//! goes where the game says, climbs steps and slopes, falls, jumps and
//! shoves what is loose. It is moved and not simulated, so it never tips.

use bevy_ecs::lifecycle::HookContext;
use bevy_ecs::prelude::*;
use bevy_ecs::world::DeferredWorld;
use bevy_math::{Mat4, Quat, Vec3};
use bevy_time::{Fixed, Time};
use bevy_transform::components::Transform;
use rapier3d::control::{CharacterLength, KinematicCharacterController};
use rapier3d::parry::bounding_volume::BoundingVolume;
use rapier3d::parry::query::{distance, ShapeCastOptions};
use rapier3d::parry::shape::Ball;
use rapier3d::prelude::{ColliderBuilder, PhysicsWorld, Pose, QueryFilter, QueryFilterFlags, QueryPipeline, Ray, RigidBodyBuilder, SharedShape, Vector};

use crate::limb::place_of;
use crate::limp::Limp;
use crate::physics::{vector, Body, Physics};
use crate::Rig;

/// How a walker is built and how it moves. Lengths in metres, times in
/// seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Build {
    pub height: f32,
    pub radius: f32,
    /// How soon it reaches the speed asked for: the share still missing
    /// falls by e in one over this many seconds, on the ground and in the
    /// air.
    pub quick: f32,
    pub quick_in_air: f32,
    /// How soon it faces the way it goes, in the same measure.
    pub turns: f32,
    /// The highest step it walks up.
    pub step: f32,
    /// The steepest slope it climbs, in radians. A steeper one it slides
    /// down.
    pub slope: f32,
    /// Its weight in kilograms against what it shoves.
    pub weight: f32,
    /// What it falls by, in metres a second squared.
    pub gravity: f32,
    /// For this long after it ran off an edge it may still jump: who
    /// presses at the very edge presses a little late.
    pub late: f32,
}

impl Default for Build {
    fn default() -> Self {
        Self {
            height: 1.6,
            radius: 0.25,
            quick: 12.0,
            quick_in_air: 3.0,
            turns: 12.0,
            step: 0.3,
            slope: 0.8,
            weight: 60.0,
            gravity: 9.81,
            late: 0.1,
        }
    }
}

/// An entity that walks. Each step its `Transform` is written from where it
/// stands and which way it faces; one under a rig is placed so that the
/// skin's first joint, as it rests, is at its feet.
#[derive(Component, Debug)]
#[component(on_discard = leave)]
pub struct Walker {
    /// The game's to set: how fast it is to go and which way, in metres a
    /// second over the ground. The height of it counts for nothing.
    pub wish: Vec3,
    /// The game's to set: jump with this speed upwards as soon as it
    /// stands, or at once if it stood a moment ago ([`Build::late`]). Taken back to `None` by the jump.
    pub jump: Option<f32>,
    build: Build,
    body: Body,
    feet: Vec3,
    /// Radians about +y from the way it rested.
    heading: f32,
    /// Which way over the ground the skin faces at rest.
    front: Vec3,
    velocity: Vec3,
    grounded: bool,
    /// How long ago it ran off the ground it stood on; endless after a
    /// jump.
    off: f32,
    struck: Option<f32>,
    /// From the entity's space, as its mesh was drawn, to one with the feet
    /// at its origin.
    home: Mat4,
    scale: Vec3,
}

/// No walker goes faster than this, whatever is asked.
const FASTEST: f32 = 50.0;

impl Walker {
    /// A walker for an entity at `at` that is drawn under `rig`, or whose
    /// own origin is at its feet if it has none. `front` is the way it faces
    /// as it rests, as its first joint has it, or the entity itself without
    /// a rig: however the level turns the figure, that stays the same. Put it on that entity. `None` for a build or a place that
    /// is none.
    #[must_use = "the body stays in the world until the component is taken off its entity"]
    pub fn new(physics: &mut Physics, build: Build, at: &Transform, rig: Option<&Rig>, front: Vec3) -> Option<Self> {
        let first = match rig {
            Some(rig) => place_of(rig.skin(), &[], 0)?,
            None => Mat4::IDENTITY,
        };
        Self::at(physics, build, at, first, front)
    }

    fn at(physics: &mut Physics, build: Build, at: &Transform, first: Mat4, front: Vec3) -> Option<Self> {
        let sound = |x: f32| x.is_finite() && x > 0.0;
        let feet = at.to_matrix().transform_point3(first.w_axis.truncate());
        let all = [build.height, build.radius, build.quick, build.quick_in_air, build.turns, build.weight, build.gravity];
        if !all.into_iter().all(sound)
            || !(0.0..build.height - 2.0 * build.radius).contains(&build.step)
            || !(0.0..std::f32::consts::FRAC_PI_2).contains(&build.slope)
            || !(build.late >= 0.0 && build.late.is_finite())
            || !feet.is_finite()
        {
            return None;
        }
        // The level's turn of a figure is in its skin or in its entity.
        let front = (at.to_matrix() * first).transform_vector3(front).with_y(0.0).try_normalize()?;
        let home = Mat4::from_translation(-feet) * at.to_matrix();
        let body = RigidBodyBuilder::kinematic_position_based().pose(centre(&build, feet));
        let shape = ColliderBuilder::new(shape(&build)).friction(0.0);
        let (body, _) = physics.world.insert(body, shape);
        Some(Self {
            wish: Vec3::ZERO,
            jump: None,
            build,
            body: Body(body),
            feet,
            heading: 0.0,
            front,
            velocity: Vec3::ZERO,
            grounded: false,
            off: f32::INFINITY,
            struck: None,
            home,
            scale: at.scale,
        })
    }

    /// Its body, for [`crate::Ragdoll::fall`] to take out of the world and
    /// for a ray to look past.
    pub fn body(&self) -> Body {
        self.body
    }
    /// Where its soles are.
    pub fn feet(&self) -> Vec3 {
        self.feet
    }
    /// How it moved in the last step, in metres a second.
    pub fn velocity(&self) -> Vec3 {
        self.velocity
    }
    pub fn grounded(&self) -> bool {
        self.grounded
    }
    /// The way it faces.
    pub fn front(&self) -> Vec3 {
        Quat::from_rotation_y(self.heading) * self.front
    }
    /// How fast the fastest body that touched it in the last step came at
    /// it, if one did.
    pub fn struck(&self) -> Option<f32> {
        self.struck
    }

    /// Stand it somewhere, still, facing as it does.
    pub fn stand(&mut self, physics: &mut Physics, feet: Vec3) {
        if !feet.is_finite() {
            return;
        }
        (self.feet, self.velocity, self.grounded, self.struck, self.jump) = (feet, Vec3::ZERO, false, None, None);
        self.off = f32::INFINITY;
        if let Some(body) = physics.world.bodies.get_mut(self.body.0) {
            body.set_position(centre(&self.build, feet), true);
        }
    }

    /// The height of the ground under `feet`, as much as a step above them
    /// and as far as `reach` below, if it is no steeper than it may be.
    fn ground(&self, queries: &QueryPipeline<'_>, feet: Vec3, reach: f32) -> Option<f32> {
        // A ball rolls up an edge where a ray would jump; the slope is the
        // ray's, since a ball on an edge finds no slope of the ground's.
        let radius = self.build.radius / 2.0;
        let top = feet + Vec3::Y * self.build.step;
        let options = ShapeCastOptions { max_time_of_impact: self.build.step + reach, ..Default::default() };
        let from = Pose::from_translation(vector(top + Vec3::Y * radius));
        let (_, met) = queries.cast_shape(&from, Vector::NEG_Y, &Ball::new(radius), options)?;
        let ray = Ray::new(vector(top), Vector::NEG_Y);
        let below = queries.cast_ray_and_get_normal(&ray, self.build.step + reach + self.build.height, true);
        let steep = below.is_some_and(|(_, below)| below.normal.y < self.build.slope.cos());
        (!steep).then_some(top.y - met.time_of_impact)
    }

    /// The entity's place for where it stands and faces.
    fn transform(&self) -> Transform {
        let turn = Quat::from_rotation_y(self.heading);
        let place = Mat4::from_rotation_translation(turn, self.feet) * self.home;
        // The scale is the entity's own, bit for bit: a turn about y and a
        // move do not touch it.
        Transform { scale: self.scale, ..Transform::from_matrix(place) }
    }

    fn go(&mut self, physics: &mut Physics, seconds: f32) {
        let wish = if self.wish.is_finite() { self.wish.with_y(0.0).clamp_length_max(FASTEST) } else { Vec3::ZERO };
        let quick = if self.grounded { self.build.quick } else { self.build.quick_in_air };
        let along = self.velocity.with_y(0.0);
        let along = along + (wish - along) * (1.0 - (-quick * seconds).exp());
        let mut up = if self.grounded { 0.0 } else { self.velocity.y };
        let mut leaps = false;
        if self.grounded || self.off < self.build.late {
            if let Some(jump) = self.jump.take().filter(|jump| jump.is_finite() && *jump > 0.0) {
                up = jump.min(FASTEST);
                leaps = true;
            }
        }
        // It is carried over the ground by what is under it and not by its
        // hull, which starts a step's height up: what is lower than that
        // is no wall. In the air the way down is the mean of the speeds
        // before and after, so that a jump is as high as its speed says at
        // any length of step.
        let stands = self.grounded && !leaps;
        let falls = if stands { 0.0 } else { self.build.gravity * seconds };
        let wanted = (along + Vec3::Y * (up - falls / 2.0)) * seconds;
        let control = KinematicCharacterController {
            offset: CharacterLength::Absolute(GAP),
            max_slope_climb_angle: self.build.slope,
            min_slope_slide_angle: self.build.slope,
            autostep: None,
            snap_to_ground: None,
            ..Default::default()
        };
        let hull = hull(&self.build);
        let over = Vec3::Y * (self.build.height + self.build.step) / 2.0;
        let filter = QueryFilter::from(QueryFilterFlags::EXCLUDE_SENSORS).exclude_rigid_body(self.body.0);
        let world = &mut physics.world;
        let mut met = Vec::new();
        let queries = world.query_pipeline_with_filter(filter);
        let at = |feet: Vec3| Pose::from_translation(vector(feet + over));
        let mut go = |from: Vec3, way: Vec3| {
            let went = control.move_shape(seconds, &queries, &*hull, &at(from), vector(way), |hit| met.push(hit)).translation;
            Vec3::new(went.x, went.y, went.z)
        };
        let from = self.feet;
        let mut feet = from + go(from, wanted);
        let went = feet - from;
        let mut speed_up = if stands { 0.0 } else { (up - falls).min(went.y / seconds - falls / 2.0) };
        // One that stood follows the ground down as far as a step; one in
        // the air has landed once the ground is at its feet.
        let reach = if stands { self.build.step } else { 0.0 };
        let ground = if speed_up > 0.0 { None } else { self.ground(&queries, feet, reach) };
        if let Some(ground) = ground {
            feet += go(feet, Vec3::Y * (ground - feet.y));
            speed_up = 0.0;
        }
        self.struck = struck(world, &shape(&self.build), &centre(&self.build, from), self.body, seconds);
        let mut queries = world.broad_phase.as_query_pipeline_mut(
            world.narrow_phase.query_dispatcher(),
            &mut world.bodies,
            &mut world.colliders,
            filter,
        );
        control.solve_character_collision_impulses(seconds, &mut queries, &*hull, self.build.weight, &met);

        self.feet = feet;
        self.off = match (ground.is_some(), leaps) {
            (true, _) => 0.0,
            (false, true) => f32::INFINITY,
            (false, false) => self.off + seconds,
        };
        self.grounded = ground.is_some();
        // What stopped it over the ground takes its speed along with it; a
        // head against a ceiling falls from there.
        self.velocity = (went / seconds).with_y(speed_up);
        if let Some(body) = world.bodies.get_mut(self.body.0) {
            body.set_next_kinematic_position(centre(&self.build, self.feet));
        }
        if wish.length() > 0.05 {
            let front = self.front();
            let way = wish.normalize();
            let off = front.cross(way).y.atan2(front.dot(way));
            self.heading += off * (1.0 - (-self.build.turns * seconds).exp());
            self.heading = self.heading.rem_euclid(std::f32::consts::TAU);
        }
    }
}

/// The gap kept between a walker and what it meets.
const GAP: f32 = 0.01;

fn shape(build: &Build) -> SharedShape {
    SharedShape::capsule_y(build.height / 2.0 - build.radius, build.radius)
}
/// The part of it that walls stop: all above the highest step.
fn hull(build: &Build) -> SharedShape {
    SharedShape::capsule_y((build.height - build.step) / 2.0 - build.radius, build.radius)
}
/// The capsule's middle for feet at `feet`, which stand the gap above the
/// ground.
fn centre(build: &Build, feet: Vec3) -> Pose {
    Pose::from_translation(vector(feet + Vec3::Y * (build.height / 2.0 + GAP)))
}

/// How fast the fastest loose body that is at `shape`, or will be within
/// this step, comes at it. The physics turns a body away in the step in
/// which it arrives, so it is asked for the step before.
fn struck(world: &PhysicsWorld, shape: &SharedShape, at: &Pose, own: Body, seconds: f32) -> Option<f32> {
    let filter = QueryFilter::only_dynamic().exclude_rigid_body(own.0);
    let queries = world.query_pipeline_with_filter(filter);
    let reach = shape.compute_aabb(at).loosened(FASTEST * seconds + 2.0 * GAP);
    let mut fastest: Option<f32> = None;
    for (_, collider) in queries.intersect_aabb_conservative(reach) {
        let Some(body) = collider.parent().and_then(|body| world.bodies.get(body)) else {
            continue;
        };
        let way = at.translation - body.center_of_mass();
        // Level with it or not, a body that comes from above strikes too.
        let speed = body.linvel().dot(way) / way.length().max(1e-6);
        let off = distance(at, &**shape, collider.position(), collider.shape()).map_or(f32::INFINITY, |found| found.distance);
        if speed > 0.0 && off <= speed * seconds + 2.0 * GAP {
            fastest = Some(fastest.map_or(speed, |most| most.max(speed)));
        }
    }
    fastest
}

/// The body leaves with the component.
fn leave(mut world: DeferredWorld, HookContext { entity, .. }: HookContext) {
    let Some(body) = world.get::<Walker>(entity).map(|walker| walker.body) else {
        return;
    };
    if let Some(mut physics) = world.get_resource_mut::<Physics>() {
        physics.world.remove_body(body.0);
    }
}

/// Move every walker by one step and put its entity there. One that is limp
/// lies.
pub(crate) fn walk(time: Res<Time<Fixed>>, mut physics: ResMut<Physics>, mut walkers: Query<(&mut Walker, &mut Transform), Without<Limp>>) {
    let seconds = time.delta_secs();
    if seconds <= 0.0 {
        return;
    }
    for (mut walker, mut at) in &mut walkers {
        walker.go(&mut physics, seconds);
        let now = walker.transform();
        if now.is_finite() && *at != now {
            *at = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ludus_scene::index::{self, Shape};

    const STEP: f32 = 1.0 / 60.0;

    fn boxed(physics: &mut Physics, body: index::Body, at: Vec3, turn: Quat, half: [f32; 3]) -> Body {
        physics.add(body, Shape::Box { centre: [0.; 3], half }, &Transform::from_translation(at).with_rotation(turn)).unwrap()
    }
    /// A floor at y = 0 and a walker on it at the origin, facing +x.
    fn world() -> (Physics, Walker) {
        let mut physics = Physics::default();
        boxed(&mut physics, index::Body::Fixed, Vec3::new(0., -0.5, 0.), Quat::IDENTITY, [40., 0.5, 40.]);
        let walker = Walker::at(&mut physics, Build::default(), &Transform::IDENTITY, Mat4::IDENTITY, Vec3::X).unwrap();
        physics.world.step();
        (physics, walker)
    }
    /// So many steps; where the feet were after each.
    fn run(physics: &mut Physics, walker: &mut Walker, steps: usize) -> Vec<Vec3> {
        (0..steps)
            .map(|_| {
                walker.go(physics, STEP);
                physics.world.step();
                walker.feet
            })
            .collect()
    }

    #[test]
    fn it_goes_as_fast_as_asked_the_way_asked_and_turns_there() {
        let (mut physics, mut walker) = world();
        run(&mut physics, &mut walker, 30);
        assert!(walker.grounded() && walker.feet.length() < 0.02, "{}", walker.feet);
        walker.wish = Vec3::new(0., 9., -4.).with_y(3.0);
        run(&mut physics, &mut walker, 60);
        let from = walker.feet;
        run(&mut physics, &mut walker, 60);
        // Four metres in a second, along -z, on the ground, facing it.
        assert!((walker.feet - from).distance(Vec3::new(0., 0., -4.)) < 0.02, "{}", walker.feet - from);
        assert!(walker.grounded() && walker.feet.y.abs() < 0.02);
        assert!(walker.front().distance(Vec3::NEG_Z) < 1e-3, "{}", walker.front());
        // What it draws is turned the same way about its feet.
        let at = walker.transform();
        assert!(at.translation.distance(walker.feet) < 1e-4 && (at.rotation * Vec3::X).distance(Vec3::NEG_Z) < 1e-3);
        // Asked to stand it stands, and keeps facing there.
        walker.wish = Vec3::ZERO;
        run(&mut physics, &mut walker, 60);
        assert!(walker.velocity().length() < 0.01 && walker.front().distance(Vec3::NEG_Z) < 1e-3);
    }

    #[test]
    fn a_jump_is_as_high_as_its_speed_says_and_lands() {
        let (mut physics, mut walker) = world();
        run(&mut physics, &mut walker, 30);
        let ground = walker.feet.y;
        walker.jump = Some(5.0);
        let path = run(&mut physics, &mut walker, 90);
        // v² / 2g up, and 2v / g until it is back.
        let top = path.iter().map(|at| at.y).fold(0.0, f32::max) - ground;
        assert!((top - 25.0 / 19.62).abs() < 0.02, "{top}");
        let down = path.iter().skip(5).position(|at| at.y < ground + 0.005).unwrap() + 6;
        assert!((down as f32 * STEP - 10.0 / 9.81).abs() < 0.04, "{down}");
        assert!(walker.grounded() && walker.jump.is_none());
        // One asked for in the air waits for the ground.
        walker.jump = Some(5.0);
        run(&mut physics, &mut walker, 10);
        walker.jump = Some(5.0);
        run(&mut physics, &mut walker, 10);
        assert!(walker.jump.is_some() && !walker.grounded());
    }

    #[test]
    fn it_still_jumps_a_moment_after_the_edge_and_once() {
        // Off a table two metres high, asked to jump so many steps later.
        let rise = |steps: usize| {
            let (mut physics, mut walker) = world();
            boxed(&mut physics, index::Body::Fixed, Vec3::new(0., 1., 0.), Quat::IDENTITY, [2., 1., 2.]);
            walker.stand(&mut physics, Vec3::Y * 2.0);
            walker.wish = Vec3::X * 4.0;
            physics.world.step();
            run(&mut physics, &mut walker, 5);
            assert!(walker.grounded());
            while walker.grounded() {
                run(&mut physics, &mut walker, 1);
                assert!(walker.feet.x < 4.0);
            }
            run(&mut physics, &mut walker, steps);
            let from = walker.feet.y;
            walker.jump = Some(5.0);
            let first = run(&mut physics, &mut walker, 3);
            let mut top = first.iter().map(|at| at.y).fold(from, f32::max) - from;
            // No second one from the air.
            walker.jump = Some(5.0);
            top = run(&mut physics, &mut walker, 40).iter().map(|at| at.y - from).fold(top, f32::max);
            top
        };
        let high = 25.0 / 19.62;
        for steps in [0, 3] {
            assert!((rise(steps) - high).abs() < 0.03, "{steps}: {}", rise(steps));
        }
        assert_eq!(rise(8), 0.0);
    }

    #[test]
    fn it_climbs_steps_and_slopes_it_may_and_no_others() {
        // A step it may climb, one it may not, a slope of 30 degrees and
        // one of 60, each 3 m along +x.
        let turned = |degrees: f32| {
            let turn = Quat::from_rotation_z(degrees.to_radians());
            // The top face of a slab goes through (3, 0).
            (Vec3::new(3., 0., 0.) + turn * Vec3::new(10., -0.5, 0.), turn, [10., 0.5, 5.])
        };
        let step = |height: f32| (Vec3::new(13., height - 0.5, 0.), Quat::IDENTITY, [10., 0.5, 5.]);
        for (what, (at, turn, half), high) in [
            ("a low step", step(0.25), Some(0.25)),
            ("a high one", step(0.45), None),
            ("a slope", turned(30.), Some(3.0 * 0.5774)),
            ("a steep one", turned(60.), None),
        ] {
            let (mut physics, mut walker) = world();
            boxed(&mut physics, index::Body::Fixed, at, turn, half);
            physics.world.step();
            walker.wish = Vec3::X * 3.0;
            for _ in 0..240 {
                run(&mut physics, &mut walker, 1);
                if walker.feet.x > 6.0 {
                    break;
                }
            }
            match high {
                Some(high) => assert!(walker.feet.x > 6.0 && (walker.feet.y - high).abs() < 0.12, "{what}: {}", walker.feet),
                None => assert!(walker.feet.x < 3.4 && walker.feet.y < 0.3, "{what}: {}", walker.feet),
            }
            if high.is_none() {
                continue;
            }
            // And back down without leaving the ground.
            walker.wish = Vec3::NEG_X * 3.0;
            run(&mut physics, &mut walker, 20);
            for _ in 0..120 {
                run(&mut physics, &mut walker, 1);
                assert!(walker.grounded(), "{what}: it hopped at {}", walker.feet);
            }
            assert!(walker.feet.x < 1.0 && walker.feet.y.abs() < 0.03, "{what}: {}", walker.feet);
        }
    }

    #[test]
    fn it_shoves_what_is_loose_and_stops_at_what_is_not_and_falls_off_edges() {
        let (mut physics, mut walker) = world();
        let half = [0.3; 3];
        let loose = boxed(&mut physics, index::Body::Dynamic, Vec3::new(1.5, 0.3, 0.), Quat::IDENTITY, half);
        boxed(&mut physics, index::Body::Fixed, Vec3::new(0., 1., -3.), Quat::IDENTITY, [5., 1., 0.5]);
        physics.world.step();
        walker.wish = Vec3::X * 2.0;
        run(&mut physics, &mut walker, 120);
        let pushed = physics.world.bodies.get(loose.0).unwrap().translation().x;
        assert!(pushed > 2.0 && walker.feet.x > 1.2, "{pushed} {}", walker.feet);
        walker.wish = Vec3::NEG_Z * 4.0;
        run(&mut physics, &mut walker, 120);
        // The wall's near face is at -2.5 and the walker 0.25 thick.
        assert!((walker.feet.z + 2.5 - 0.25).abs() < 0.05, "{}", walker.feet);
        walker.stand(&mut physics, Vec3::new(39.5, 0., 0.));
        assert_eq!(walker.velocity(), Vec3::ZERO);
        walker.wish = Vec3::X * 4.0;
        run(&mut physics, &mut walker, 60);
        assert!(!walker.grounded() && walker.feet.y < -1.0, "{}", walker.feet);
    }

    #[test]
    fn a_ball_rolled_at_it_strikes_it_at_the_balls_speed_and_a_still_crate_does_not() {
        let (mut physics, mut walker) = world();
        let ball = physics.add(index::Body::Dynamic, Shape::Ball { centre: [0.; 3], radius: 0.5 }, &Transform::from_xyz(5., 0.5, 0.)).unwrap();
        run(&mut physics, &mut walker, 20);
        let mass = physics.mass(ball).unwrap();
        physics.push(ball, Vec3::NEG_X * 6.0 * mass);
        let mut most = None;
        for step in 0..90 {
            run(&mut physics, &mut walker, 1);
            if walker.struck().is_some() {
                most = most.max(Some(step));
                let speed = walker.struck().unwrap();
                assert!((3.0..6.5).contains(&speed), "{speed}");
                break;
            }
        }
        assert!(most.is_some_and(|step| step > 30), "{most:?}");
        // It does not go through.
        run(&mut physics, &mut walker, 60);
        assert!(physics.world.bodies.get(ball.0).unwrap().translation().x > walker.feet.x + 0.7);

        let (mut physics, mut walker) = world();
        boxed(&mut physics, index::Body::Dynamic, Vec3::new(1.5, 0.3, 0.), Quat::IDENTITY, [0.3; 3]);
        run(&mut physics, &mut walker, 30);
        walker.wish = Vec3::X * 4.0;
        for _ in 0..60 {
            run(&mut physics, &mut walker, 1);
            assert!(walker.struck().is_none_or(|speed| speed < 0.5), "{:?}", walker.struck());
        }
    }

    /// A level's turn of a figure is in its skin or in its entity, and in
    /// either it faces the way it is drawn.
    #[test]
    fn a_figure_the_level_turned_faces_where_it_is_drawn() {
        let turned = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
        for (entity, skin) in [(turned, Quat::IDENTITY), (Quat::IDENTITY, turned)] {
            let mut physics = Physics::default();
            let at = Transform::from_rotation(entity);
            let mut walker = Walker::at(&mut physics, Build::default(), &at, Mat4::from_quat(skin), Vec3::Z).unwrap();
            assert!(walker.front().distance(Vec3::X) < 1e-5, "{}", walker.front());
            walker.heading = 1.0;
            let drawn = walker.transform().rotation * skin * Vec3::Z;
            assert!(walker.front().distance(drawn) < 1e-5, "{} {drawn}", walker.front());
        }
    }

    /// A figure drawn away from its entity's origin turns about its own
    /// feet, and one that is no figure is refused with nothing left behind.
    #[test]
    fn it_is_placed_by_its_feet_and_leaves_with_its_component() {
        let mut physics = Physics::default();
        let first = Vec3::new(5., 1., -3.);
        let at = Transform::from_xyz(1., 0., 0.).with_scale(Vec3::splat(2.0));
        let mut walker = Walker::at(&mut physics, Build::default(), &at, Mat4::from_translation(first), Vec3::Z).unwrap();
        assert!(walker.feet().distance(Vec3::new(11., 2., -6.)) < 1e-5);
        assert!(walker.transform().translation.distance(at.translation) < 1e-5 && walker.transform().scale == at.scale);
        walker.heading = std::f32::consts::FRAC_PI_2;
        walker.stand(&mut physics, Vec3::new(7., 7., 7.));
        let now = walker.transform();
        assert!(now.transform_point(first).distance(Vec3::splat(7.0)) < 1e-4);
        assert!((now.transform_point(first + Vec3::Z) - Vec3::splat(7.0)).distance(Vec3::X * 2.0) < 1e-4);

        for bad in [
            Build { height: 0.4, ..Build::default() },
            Build { step: 2.0, ..Build::default() },
            Build { slope: 1.6, ..Build::default() },
            Build { weight: f32::NAN, ..Build::default() },
        ] {
            assert!(Walker::at(&mut physics, bad, &at, Mat4::from_translation(first), Vec3::Z).is_none(), "{bad:?}");
        }
        assert!(Walker::at(&mut physics, Build::default(), &at, Mat4::from_translation(first), Vec3::Y).is_none());
        assert_eq!(physics.world.bodies.len(), 1);
        let mut world = World::new();
        world.insert_resource(physics);
        let figure = world.spawn(walker).id();
        world.despawn(figure);
        assert_eq!(world.resource::<Physics>().world.bodies.len(), 0);
    }

    #[test]
    fn a_walker_may_go_in_any_order() {
        let walking = || {
            let (physics, walker) = world();
            let own = walker.body();
            let mut world = World::new();
            world.insert_resource(physics);
            let figure = world.spawn(walker).id();
            (world, figure, own)
        };
        let left = |world: &World| world.resource::<Physics>().world.bodies.len();
        // Its body taken out before it, and another put there: that stays.
        let (mut world, figure, own) = walking();
        let mut physics = world.resource_mut::<Physics>();
        assert!(physics.world.remove_body(own.0).is_some());
        let later = physics.world.insert_body(RigidBodyBuilder::dynamic());
        world.despawn(figure);
        assert_eq!(left(&world), 2);
        assert!(world.resource::<Physics>().world.bodies.get(later).is_some());
        // Another walker in place of the first: the first's body goes.
        let (mut world, figure, own) = walking();
        let next = Walker::at(&mut world.resource_mut::<Physics>(), Build::default(), &Transform::IDENTITY, Mat4::IDENTITY, Vec3::X);
        world.entity_mut(figure).insert(next.unwrap());
        assert_eq!(left(&world), 2);
        assert!(world.resource::<Physics>().world.bodies.get(own.0).is_none());
        // The physics gone first, and everything at once.
        let (mut world, figure, _) = walking();
        world.remove_resource::<Physics>();
        world.despawn(figure);
        let (mut world, ..) = walking();
        world.clear_all();
        let (world, ..) = walking();
        drop(world);
    }
}
