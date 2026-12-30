//! Ragdolls (docs/spec/ludus.md §9.46): a rig handed to the physics. Its
//! listed joints become capsules held together at the joints, and each step
//! writes the rig's joints from where the capsules went.

use bevy_ecs::lifecycle::HookContext;
use bevy_ecs::prelude::*;
use bevy_ecs::world::DeferredWorld;
use bevy_math::{Mat4, Quat, Vec3};
use bevy_transform::components::Transform;
use ludus_scene::index::Skin;
use rapier3d::parry::query::intersection_test;
use rapier3d::prelude::{
    ColliderBuilder, GenericJointBuilder, JointAxesMask, JointAxis, Pose, RigidBodyBuilder, Rotation, SharedShape, Vector,
};

use crate::limb::{place_of, turn_of};
use crate::physics::{Body, Physics};
use crate::Rig;

/// A part slower than this, in metres and radians a second, for the
/// physics' two seconds is at rest.
const STILL: f32 = 0.02;

/// How a part turns against the part it hangs from, measured from the way
/// the skin rests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Bend {
    /// Any way, as far as this many radians about each axis: a shoulder.
    Ball(f32),
    /// About one axis of the joint's own space, between two angles in
    /// radians: a knee.
    Hinge { axis: Vec3, from: f32, to: f32 },
    /// Not at all, and against nothing: it stays where it is in the world,
    /// and what hangs from it hangs. A chain's hook.
    Held,
}

/// A capsule for one joint, from the joint to `to` in the joint's space.
#[derive(Clone, Copy, Debug)]
pub struct Part {
    pub joint: usize,
    pub to: Vec3,
    /// Metres in the joint's space.
    pub radius: f32,
    pub bend: Bend,
}

impl Part {
    /// The bone from joint `joint` to joint `end` under it, as the skin
    /// rests. `None` if the rig has no such bone.
    pub fn bone(rig: &Rig, joint: &str, end: &str, radius: f32, bend: Bend) -> Option<Self> {
        let (joint, end) = (rig.joint(joint)?, rig.joint(end)?);
        let skin = rig.skin();
        let to = place_of(skin, &[], joint)?.inverse().transform_point3(place_of(skin, &[], end)?.w_axis.truncate());
        (to.is_finite() && to.length() > 0.0).then_some(Self { joint, to, radius, bend })
    }
}

/// What a rig falls apart into. A joint that is no part keeps the turn it
/// had against its parent.
#[derive(Component, Clone, Debug)]
pub struct Ragdoll {
    pub parts: Vec<Part>,
    /// Kilograms a cubic metre. A body is about 1,000.
    pub density: f32,
    /// How soon a swing dies out: the share of its speed a part loses in a
    /// second, as air and flesh take it. 0.3 suits a body.
    pub damping: f32,
}

#[derive(Clone, Copy, Debug)]
struct Piece {
    joint: usize,
    body: Body,
    /// Hangs from another part, so its bone keeps its length.
    hangs: bool,
}

/// A rig that has fallen: nothing poses it but its bodies. Take the
/// component off (or the entity away) and the bodies are gone and its own
/// body is back.
#[derive(Component, Debug)]
#[component(on_discard = rise)]
pub struct Limp {
    pieces: Vec<Piece>,
    own: Option<Body>,
}

impl Limp {
    /// The body of a joint's part, to push or to follow.
    pub fn body(&self, joint: usize) -> Option<Body> {
        self.pieces.iter().find(|piece| piece.joint == joint).map(|piece| piece.body)
    }
}

/// A body's place for a joint's: no scale. `None` where the joint is not
/// scaled alike every way, since turns then do not carry over.
fn pose_of(place: &Mat4) -> Option<(Vec3, Quat, f32)> {
    let (scale, turn, at) = place.to_scale_rotation_translation();
    let even = scale.min_element() > 0.0 && scale.max_element() - scale.min_element() <= 0.01 * scale.max_element();
    (even && place.is_finite()).then(|| (at, turn.normalize(), scale.x))
}
fn vector(v: Vec3) -> Vector {
    Vector::new(v.x, v.y, v.z)
}
fn pose(at: Vec3, turn: Quat) -> Pose {
    Pose::from_parts(vector(at), Rotation::from_xyzw(turn.x, turn.y, turn.z, turn.w))
}

impl Ragdoll {
    /// Let `rig`, whose entity is at `at`, fall from the pose it is in,
    /// moving at `velocity`. Put what this returns on the entity. `own` is
    /// the entity's own body, which is out of the world until it rises.
    ///
    /// `None`, and nothing changed, if a part is no part of the rig, comes
    /// twice, has a size or limit that is none, or if a joint is scaled
    /// unevenly.
    #[must_use = "the bodies stay in the world until the component is taken off its entity"]
    pub fn fall(&self, physics: &mut Physics, rig: &Rig, at: &Transform, velocity: Vec3, own: Option<Body>) -> Option<Limp> {
        self.drop(physics, (rig.skin(), &rig.joints), at, velocity, own)
    }

    fn drop(
        &self,
        physics: &mut Physics,
        (skin, joints): (&Skin, &[Transform]),
        at: &Transform,
        velocity: Vec3,
        own: Option<Body>,
    ) -> Option<Limp> {
        struct Made {
            at: Vec3,
            turn: Quat,
            to: Vec3,
            radius: f32,
            rest: Quat,
            from: Option<usize>,
        }
        let at = at.to_matrix();
        let mut parts = self.parts.clone();
        // A part's elders come before it.
        parts.sort_by_key(|part| part.joint);
        let sound = |x: f32| x.is_finite() && x > 0.0;
        if parts.is_empty()
            || parts.windows(2).any(|pair| pair[0].joint == pair[1].joint)
            || !sound(self.density)
            || !(self.damping >= 0.0 && self.damping.is_finite())
            || !velocity.is_finite()
        {
            return None;
        }
        let mut made: Vec<Made> = Vec::with_capacity(parts.len());
        for part in &parts {
            let place = at * place_of(skin, joints, part.joint)?;
            let (from, turn, scale) = pose_of(&place)?;
            let (to, radius) = (part.to * scale, part.radius * scale);
            let bends = match part.bend {
                Bend::Ball(far) => (0.0..std::f32::consts::PI).contains(&far),
                Bend::Hinge { axis, from, to } => {
                    axis.try_normalize().is_some() && from <= to && from > -std::f32::consts::PI && to < std::f32::consts::PI
                }
                Bend::Held => true,
            };
            if !(to.is_finite() && sound(radius) && bends) {
                return None;
            }
            let mut elder = skin.joints.get(part.joint)?.parent;
            let mut hangs = None;
            while let (Some(joint), None) = (elder, hangs) {
                hangs = parts.iter().position(|part| part.joint == joint as usize);
                elder = skin.joints.get(joint as usize)?.parent;
            }
            if part.bend == Bend::Held {
                hangs = None;
            }
            made.push(Made { at: from, turn, to, radius, rest: turn_of(&place_of(skin, &[], part.joint)?), from: hangs });
        }

        let world = &mut physics.world;
        let mut pieces = Vec::with_capacity(parts.len());
        for (part, made) in parts.iter().zip(&made) {
            let body = match part.bend {
                Bend::Held => RigidBodyBuilder::fixed(),
                _ => RigidBodyBuilder::dynamic()
                    .linvel(vector(velocity))
                    .linear_damping(self.damping)
                    .angular_damping(self.damping),
            };
            let shape = ColliderBuilder::capsule_from_endpoints(Vector::ZERO, vector(made.to), made.radius).density(self.density);
            let (body, _) = world.insert(body.pose(pose(made.at, made.turn)), shape);
            // What still sinks slowly is not yet at rest.
            if let Some(body) = world.bodies.get_mut(body) {
                body.activation_mut().normalized_linear_threshold = STILL;
                body.activation_mut().angular_threshold = STILL;
            }
            pieces.push(Piece { joint: part.joint, body: Body(body), hangs: made.from.is_some() });
        }
        for (at, (part, one)) in parts.iter().zip(&made).enumerate() {
            if let Some(from) = one.from {
                let other = &made[from];
                // The hinge's axis, or any, is the frames' x; at rest the
                // two frames are turned alike.
                let axis = match part.bend {
                    Bend::Hinge { axis, .. } => axis.normalize(),
                    _ => Vec3::X,
                };
                let frame = Quat::from_rotation_arc(Vec3::X, axis);
                let anchor = other.turn.inverse() * (one.at - other.at);
                let locked = match part.bend {
                    Bend::Hinge { .. } => JointAxesMask::LOCKED_REVOLUTE_AXES,
                    _ => JointAxesMask::LOCKED_SPHERICAL_AXES,
                };
                let mut joint = GenericJointBuilder::new(locked)
                    .local_frame1(pose(anchor, (other.rest.inverse() * one.rest * frame).normalize()))
                    .local_frame2(pose(Vec3::ZERO, frame))
                    .contacts_enabled(false);
                match part.bend {
                    Bend::Hinge { from, to, .. } => joint = joint.limits(JointAxis::AngX, [from, to]),
                    Bend::Ball(far) => {
                        for axis in [JointAxis::AngX, JointAxis::AngY, JointAxis::AngZ] {
                            joint = joint.limits(axis, [-far, far]);
                        }
                    }
                    Bend::Held => {}
                }
                world.insert_impulse_joint(pieces[from].body.0, pieces[at].body.0, joint);
            }
            // Parts that are in one another from the start (two thighs at
            // the hips) would be thrown apart: they never meet. A joint
            // that holds nothing says so.
            for (to, other) in made.iter().enumerate().take(at) {
                if one.from == Some(to) {
                    continue;
                }
                let shape = |made: &Made| SharedShape::capsule(Vector::ZERO, vector(made.to), made.radius);
                let (a, b) = (pose(one.at, one.turn), pose(other.at, other.turn));
                if intersection_test(&a, &*shape(one).0, &b, &*shape(other).0).map_or(true, |met| met.intersecting) {
                    let free = GenericJointBuilder::new(JointAxesMask::empty()).contacts_enabled(false);
                    world.insert_impulse_joint(pieces[to].body.0, pieces[at].body.0, free);
                }
            }
        }
        if let Some(own) = own.and_then(|own| world.bodies.get_mut(own.0)) {
            own.set_enabled(false);
        }
        Some(Limp { pieces, own })
    }
}

/// The bodies leave with the component.
fn rise(mut world: DeferredWorld, HookContext { entity, .. }: HookContext) {
    let Some(limp) = world.get::<Limp>(entity) else {
        return;
    };
    let (bodies, own) = (limp.pieces.iter().map(|piece| piece.body).collect::<Vec<_>>(), limp.own);
    let Some(mut physics) = world.get_resource_mut::<Physics>() else {
        return;
    };
    for body in bodies {
        physics.world.remove_body(body.0);
    }
    if let Some(own) = own.and_then(|own| physics.world.bodies.get_mut(own.0)) {
        own.set_enabled(true);
    }
}

impl Limp {
    /// The pose `was` with each part as its body lies.
    fn lie(&self, physics: &Physics, skin: &Skin, was: &[Transform], at: &Mat4) -> Vec<Transform> {
        let mut joints = was.to_vec();
        // Elders first: a part's turn is told against where its parent is
        // by now.
        for piece in &self.pieces {
            let Some(body) = physics.world.bodies.get(piece.body.0) else {
                continue;
            };
            let (t, r) = (body.translation(), body.rotation());
            let (place, turn) = (Vec3::new(t.x, t.y, t.z), Quat::from_xyzw(r.x, r.y, r.z, r.w));
            let parent = match skin.joints.get(piece.joint).and_then(|joint| joint.parent) {
                Some(parent) => place_of(skin, &joints, parent as usize).map(|parent| *at * parent),
                None => Some(*at),
            };
            let (Some(parent), Some(joint)) = (parent, joints.get_mut(piece.joint)) else {
                continue;
            };
            let mut now = *joint;
            now.rotation = (turn_of(&parent).inverse() * turn).normalize();
            if !piece.hangs {
                now.translation = parent.inverse().transform_point3(place);
            }
            if now.is_finite() {
                *joint = now;
            }
        }
        joints
    }
}

/// Pose each limp rig as its bodies lie. One at rest is left untouched, so
/// nothing is sent for it.
pub(crate) fn settle(physics: Res<Physics>, mut rigs: Query<(&Limp, &mut Rig, &Transform)>) {
    for (limp, mut rig, at) in &mut rigs {
        let joints = limp.lie(&physics, rig.skin(), &rig.joints, &at.to_matrix());
        let moved = rig.joints.iter().zip(&joints).any(|(was, now)| {
            was.translation.distance_squared(now.translation) > 1e-12 || was.rotation.dot(now.rotation).abs() < 1.0 - 1e-7
        });
        if moved {
            rig.joints = joints;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ludus_scene::index::{self, Joint};

    fn joint(name: &str, parent: Option<u32>, translation: [f32; 3]) -> Joint {
        Joint {
            name: name.into(),
            parent,
            translation,
            rotation: [0., 0., 0., 1.],
            scale: [1.; 3],
            inverse_bind: [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
        }
    }
    /// Four links of half a metre along +x, with a joint of no part in the
    /// second.
    fn chain() -> Skin {
        Skin {
            joints: vec![
                joint("hook", None, [0., 0., 0.]),
                joint("one", Some(0), [0., 0., 0.]),
                joint("two", Some(1), [0.5, 0., 0.]),
                joint("bead", Some(2), [0.25, 0., 0.]),
                joint("three", Some(3), [0.25, 0., 0.]),
            ],
        }
    }
    fn part(joint: usize, bend: Bend) -> Part {
        Part { joint, to: Vec3::X * 0.5, radius: 0.05, bend }
    }
    fn resting(skin: &Skin) -> Vec<Transform> {
        skin.joints.iter().map(crate::rest).collect()
    }
    fn end(skin: &Skin, joints: &[Transform], at: &Transform, joint: usize) -> Vec3 {
        (at.to_matrix() * place_of(skin, joints, joint).unwrap()).transform_point3(Vec3::X * 0.5)
    }
    #[track_caller]
    fn near(a: Vec3, b: [f32; 3], far: f32) {
        assert!(a.distance(Vec3::from(b)) < far, "{a} is not {b:?}");
    }
    fn wait(physics: &mut Physics, seconds: f32) {
        for _ in 0..(seconds as f64 * crate::TICK_RATE) as usize {
            physics.world.step();
        }
    }

    #[test]
    fn a_chain_let_go_hangs_straight_down_from_its_hook() {
        let (skin, mut physics) = (chain(), Physics::default());
        let pose = resting(&skin);
        // At (3, 5, 0), twice the size, turned a quarter about y: the chain
        // starts out along the world's -z.
        let at = Transform::from_xyz(3., 5., 0.)
            .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2))
            .with_scale(Vec3::splat(2.0));
        let free = Bend::Ball(3.0);
        let doll = Ragdoll { parts: vec![part(4, free), part(0, Bend::Held), part(1, free), part(2, free)], density: 1000.0, damping: 2.0 };
        let limp = doll.drop(&mut physics, (&skin, &pose), &at, Vec3::ZERO, None).unwrap();
        // Nothing has moved yet: the pose is as it was.
        for (was, now) in pose.iter().zip(limp.lie(&physics, &skin, &pose, &at.to_matrix())) {
            assert!(was.translation.distance(now.translation) < 1e-5 && was.rotation.dot(now.rotation).abs() > 1.0 - 1e-6);
        }
        // It swings past the hook first: after half a second it is
        // elsewhere than at the start and at the end.
        wait(&mut physics, 0.5);
        let swinging = limp.lie(&physics, &skin, &pose, &at.to_matrix());
        assert!(end(&skin, &swinging, &at, 4).distance(Vec3::new(3., 2., 0.)) > 0.3);
        wait(&mut physics, 30.0);
        let hung = limp.lie(&physics, &skin, &pose, &at.to_matrix());
        // Three links of a metre each, straight down.
        for (joint, down) in [(1, 1.0), (2, 2.0), (4, 3.0)] {
            near(end(&skin, &hung, &at, joint), [3., 5. - down, 0.], 0.03);
        }
        // The hook has not moved, nor the bead on its link; bones keep
        // their lengths and joints their scales.
        for at in [0, 3] {
            assert!(hung[at].translation.distance(pose[at].translation) < 1e-5 && hung[at].rotation == pose[at].rotation);
        }
        for (was, now) in pose.iter().zip(&hung) {
            assert!(was.translation.distance(now.translation) < 1e-5 && was.scale == now.scale);
        }
    }

    #[test]
    fn a_knee_bends_as_far_as_its_limit_and_no_farther() {
        let skin = chain();
        let pose = resting(&skin);
        let at = Transform::from_xyz(0., 5., 0.);
        // Held level, free to fall about z, but only by an eighth of a
        // turn; and one that may only bend up, which stays level.
        for (from, to, down) in [(-std::f32::consts::FRAC_PI_4, 0.5, std::f32::consts::FRAC_PI_4), (0.0, 1.0, 0.0)] {
            let mut physics = Physics::default();
            let hinge = Bend::Hinge { axis: Vec3::Z, from, to };
            let doll = Ragdoll { parts: vec![part(0, Bend::Held), part(1, hinge)], density: 1000.0, damping: 1.0 };
            let limp = doll.drop(&mut physics, (&skin, &pose), &at, Vec3::ZERO, None).unwrap();
            wait(&mut physics, 10.0);
            let now = limp.lie(&physics, &skin, &pose, &at.to_matrix());
            near(end(&skin, &now, &at, 1), [0.5 * down.cos(), 5. - 0.5 * down.sin(), 0.], 0.02);
        }
    }

    #[test]
    fn a_fall_ends_on_the_floor_at_rest_and_leaves_with_its_component() {
        let skin = chain();
        let pose = resting(&skin);
        let mut world = World::new();
        let mut physics = Physics::default();
        let floor = index::Shape::Box { centre: [0.; 3], half: [20., 0.5, 20.] };
        physics.add(index::Body::Fixed, floor, &Transform::from_xyz(0., -0.5, 0.)).unwrap();
        // The figure's own body is in the way of its parts until they fall.
        let own = index::Shape::Box { centre: [0.; 3], half: [1., 0.5, 1.] };
        let own = physics.add(index::Body::Fixed, own, &Transform::from_xyz(0., 0.5, 0.)).unwrap();
        let at = Transform::from_xyz(0., 1.5, 0.).with_rotation(Quat::from_rotation_z(0.5));
        let ball = Bend::Ball(0.6);
        let doll = Ragdoll { parts: vec![part(1, ball), part(2, ball), part(4, ball)], density: 1000.0, damping: 1.0 };
        let limp = doll.drop(&mut physics, (&skin, &pose), &at, Vec3::X, Some(own)).unwrap();
        assert_eq!(physics.world.bodies.len(), 5);
        // Half a metre of capsule 5 cm thick: its middle and one ball.
        let mass = std::f32::consts::PI * 0.0025 * (0.5 + 4.0 / 3.0 * 0.05) * 1000.0;
        assert!((physics.mass(limp.body(4).unwrap()).unwrap() - mass).abs() < 0.01 * mass);
        assert!(limp.body(3).is_none());
        wait(&mut physics, 12.0);
        let now = limp.lie(&physics, &skin, &pose, &at.to_matrix());
        for joint in [1, 2, 4] {
            let end = end(&skin, &now, &at, joint);
            assert!((end.y - 0.05).abs() < 0.01, "{joint}: {end}");
            let speed = physics.velocity(limp.body(joint).unwrap()).unwrap().length();
            assert!(speed < 0.01, "{joint}: {speed}");
        }
        assert!(!physics.world.bodies.get(own.0).unwrap().is_enabled());
        world.insert_resource(physics);
        let figure = world.spawn(limp).id();
        world.entity_mut(figure).remove::<Limp>();
        let physics = world.resource::<Physics>();
        assert_eq!(physics.world.bodies.len(), 2);
        assert_eq!(physics.world.impulse_joints().count(), 0);
        assert!(physics.world.bodies.get(own.0).unwrap().is_enabled());
    }

    /// However a limp rig is taken down, nothing panics and no body stays.
    #[test]
    fn a_limp_rig_may_go_in_any_order() {
        let skin = chain();
        let ball = Bend::Ball(1.0);
        let doll = Ragdoll { parts: vec![part(1, ball), part(2, ball), part(4, ball)], density: 1000.0, damping: 1.0 };
        let fallen = || {
            let (mut world, mut physics) = (World::new(), Physics::default());
            let shape = index::Shape::Ball { centre: [0.; 3], radius: 1.0 };
            let own = physics.add(index::Body::Dynamic, shape, &Transform::IDENTITY).unwrap();
            let limp = doll.drop(&mut physics, (&skin, &resting(&skin)), &Transform::IDENTITY, Vec3::ZERO, Some(own)).unwrap();
            let (piece, handles) = (limp.body(2).unwrap(), limp.pieces.iter().map(|p| p.body).collect::<Vec<_>>());
            world.insert_resource(physics);
            let figure = world.spawn(limp).id();
            assert_eq!(world.resource::<Physics>().world.bodies.len(), 4);
            (world, figure, own, piece, handles)
        };
        let left = |world: &World| world.resource::<Physics>().world.bodies.len();
        // The entity despawned.
        let (mut world, figure, ..) = fallen();
        world.despawn(figure);
        assert_eq!(left(&world), 1);
        // One part and the figure's own body taken out before it, and
        // another body put where they were: that one stays.
        let (mut world, figure, own, piece, _) = fallen();
        let mut physics = world.resource_mut::<Physics>();
        assert!(physics.world.remove_body(piece.0).is_some() && physics.world.remove_body(own.0).is_some());
        let later = physics.world.insert_body(RigidBodyBuilder::dynamic());
        physics.world.step();
        world.despawn(figure);
        assert_eq!(left(&world), 1);
        assert!(world.resource::<Physics>().world.bodies.get(later).is_some());
        // A second fall in place of the first: the first's bodies go.
        let (mut world, figure, _, _, first) = fallen();
        let limp = doll
            .drop(&mut world.resource_mut::<Physics>(), (&skin, &resting(&skin)), &Transform::IDENTITY, Vec3::ZERO, None)
            .unwrap();
        world.entity_mut(figure).insert(limp);
        assert_eq!(left(&world), 4);
        assert!(first.iter().all(|body| world.resource::<Physics>().world.bodies.get(body.0).is_none()));
        // The physics gone first, and everything at once.
        let (mut world, figure, ..) = fallen();
        world.remove_resource::<Physics>();
        world.despawn(figure);
        let (mut world, ..) = fallen();
        world.clear_all();
        let (world, ..) = fallen();
        drop(world);
    }

    /// Two thighs in one another at the hips and a trunk above: nothing is
    /// thrown apart, so with no weight nothing moves.
    #[test]
    fn parts_that_start_inside_one_another_are_not_thrown_apart() {
        let skin = Skin {
            joints: vec![
                joint("trunk", None, [0., 1., 0.]),
                joint("left", Some(0), [-0.05, 0., 0.]),
                joint("right", Some(0), [0.05, 0., 0.]),
            ],
        };
        let pose = resting(&skin);
        let mut physics = Physics::default();
        physics.world.gravity = Vector::ZERO;
        let bone = |joint, to, bend| Part { joint, to, radius: 0.1, bend };
        let ball = Bend::Ball(1.0);
        let doll = Ragdoll {
            parts: vec![bone(0, Vec3::Y * 0.5, ball), bone(1, Vec3::NEG_Y * 0.4, ball), bone(2, Vec3::NEG_Y * 0.4, ball)],
            density: 1000.0,
            damping: 0.0,
        };
        let limp = doll.drop(&mut physics, (&skin, &pose), &Transform::IDENTITY, Vec3::ZERO, None).unwrap();
        wait(&mut physics, 2.0);
        for (was, now) in pose.iter().zip(limp.lie(&physics, &skin, &pose, &Mat4::IDENTITY)) {
            assert!(was.translation.distance(now.translation) < 1e-3 && was.rotation.dot(now.rotation).abs() > 0.99999, "{now:?}");
        }
    }

    #[test]
    fn a_ragdoll_that_is_none_changes_nothing() {
        let skin = chain();
        let pose = resting(&skin);
        let ball = Bend::Ball(1.0);
        let good = Ragdoll { parts: vec![part(1, ball), part(2, ball)], density: 1000.0, damping: 1.0 };
        let with = |change: &dyn Fn(&mut Ragdoll)| {
            let mut doll = good.clone();
            change(&mut doll);
            doll
        };
        let even = Transform::IDENTITY;
        let cases: [(&str, Ragdoll, Transform, Vec3); 12] = [
            ("no parts", with(&|d| d.parts.clear()), even, Vec3::ZERO),
            ("twice", with(&|d| d.parts[1].joint = 1), even, Vec3::ZERO),
            ("no joint", with(&|d| d.parts[1].joint = 9), even, Vec3::ZERO),
            ("no thickness", with(&|d| d.parts[1].radius = 0.0), even, Vec3::ZERO),
            ("no end", with(&|d| d.parts[1].to.x = f32::NAN), even, Vec3::ZERO),
            ("no weight", with(&|d| d.density = 0.0), even, Vec3::ZERO),
            ("pushed on", with(&|d| d.damping = -1.0), even, Vec3::ZERO),
            ("round and round", with(&|d| d.parts[1].bend = Bend::Ball(4.0)), even, Vec3::ZERO),
            ("no axis", with(&|d| d.parts[1].bend = Bend::Hinge { axis: Vec3::ZERO, from: 0.0, to: 1.0 }), even, Vec3::ZERO),
            ("backwards", with(&|d| d.parts[1].bend = Bend::Hinge { axis: Vec3::Z, from: 1.0, to: 0.0 }), even, Vec3::ZERO),
            ("uneven", good.clone(), Transform::from_scale(Vec3::new(1., 2., 1.)), Vec3::ZERO),
            ("no speed", good.clone(), even, Vec3::splat(f32::INFINITY)),
        ];
        let mut physics = Physics::default();
        for (what, doll, at, velocity) in cases {
            assert!(doll.drop(&mut physics, (&skin, &pose), &at, velocity, None).is_none(), "{what}");
            assert_eq!(physics.world.bodies.len(), 0, "{what}");
        }
        assert!(good.drop(&mut physics, (&skin, &pose), &even, Vec3::ZERO, None).is_some());
    }
}
