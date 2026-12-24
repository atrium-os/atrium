//! Rigid bodies. The world is rapier's; an entity with a [`Body`] has its
//! `Transform` written from its body after every step.

use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3};
use bevy_transform::components::Transform;
use ludus_scene::index;
use rapier3d::prelude::{ColliderBuilder, PhysicsWorld, Pose, RigidBodyBuilder, RigidBodyHandle, Rotation, Vector};

use crate::TICK_RATE;

/// An entity's rigid body.
#[derive(Component, Clone, Copy, Debug)]
pub struct Body(RigidBodyHandle);

#[derive(Resource)]
pub struct Physics {
    world: PhysicsWorld,
}

impl Default for Physics {
    fn default() -> Self {
        let mut world = PhysicsWorld::default();
        world.integration_parameters.dt = (1.0 / TICK_RATE) as f32;
        Self { world }
    }
}

fn vector(v: Vec3) -> Vector {
    Vector::new(v.x, v.y, v.z)
}

impl Physics {
    /// A body for a model: its shape in mesh space, scaled and placed as
    /// the model is. `None` for a shape that is no shape.
    pub(crate) fn add(&mut self, body: index::Body, shape: index::Shape, at: &Transform) -> Option<Body> {
        let scale = at.scale.abs();
        let (collider, centre) = match shape {
            index::Shape::None => return None,
            index::Shape::Box { centre, half } => {
                let half = Vec3::from(half) * scale;
                (ColliderBuilder::cuboid(half.x, half.y, half.z), Vec3::from(centre) * at.scale)
            }
            index::Shape::Ball { centre, radius } => {
                (ColliderBuilder::ball(radius * scale.max_element()), Vec3::from(centre) * at.scale)
            }
        };
        let [x, y, z, w] = at.rotation.to_array();
        let pose = Pose::from_parts(vector(at.translation), Rotation::from_xyzw(x, y, z, w));
        let builder = match body {
            index::Body::None => return None,
            index::Body::Fixed => RigidBodyBuilder::fixed(),
            index::Body::Dynamic => RigidBodyBuilder::dynamic(),
        };
        let (handle, _) = self.world.insert(builder.pose(pose), collider.translation(vector(centre)));
        Some(Body(handle))
    }

    /// Push a body: a change of momentum, in newton seconds, through its
    /// centre of mass.
    pub fn push(&mut self, body: Body, impulse: Vec3) {
        if let Some(body) = self.world.bodies.get_mut(body.0) {
            body.apply_impulse(vector(impulse), true);
        }
    }

    /// Put a body somewhere, at rest and awake.
    pub fn place(&mut self, body: Body, translation: Vec3) {
        if let Some(body) = self.world.bodies.get_mut(body.0) {
            body.set_translation(vector(translation), true);
            body.set_linvel(vector(Vec3::ZERO), true);
            body.set_angvel(vector(Vec3::ZERO), true);
        }
    }

    /// A body's velocity in metres a second.
    pub fn velocity(&self, body: Body) -> Option<Vec3> {
        let v = self.world.bodies.get(body.0)?.linvel();
        Some(Vec3::new(v.x, v.y, v.z))
    }

    pub fn mass(&self, body: Body) -> Option<f32> {
        Some(self.world.bodies.get(body.0)?.mass())
    }
}

pub(crate) fn step(mut physics: ResMut<Physics>) {
    physics.world.step();
}

/// Write each body's pose to its entity. A body that did not move leaves
/// its `Transform` untouched, so nothing is sent for it.
pub(crate) fn settle(physics: Res<Physics>, mut bodies: Query<(&Body, &mut Transform)>) {
    for (body, mut transform) in &mut bodies {
        let Some(body) = physics.world.bodies.get(body.0) else {
            continue;
        };
        if body.is_fixed() {
            continue;
        }
        let (t, r) = (body.translation(), body.rotation());
        let translation = Vec3::new(t.x, t.y, t.z);
        let rotation = Quat::from_xyzw(r.x, r.y, r.z, r.w);
        if transform.translation != translation || transform.rotation != rotation {
            transform.translation = translation;
            transform.rotation = rotation;
        }
    }
}
