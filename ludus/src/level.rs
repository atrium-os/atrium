//! A cooked level becomes entities, bodies and a scene.

use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3};
use bevy_transform::components::Transform;
use ludus_scene::index::{self, Index};
use ludus_scene::{Environment, Scene, Sun};

use crate::physics::Physics;
use crate::{joint_rows, placement, Drawn, Rig, View};

pub struct Level;

fn at_index<T>(entries: &[T], at: u32) -> Option<&T> {
    entries.get(usize::try_from(at).ok()?)
}

impl Level {
    /// Name every asset of `index` to the worker, place every model, and
    /// spawn an entity for each with its `Transform`, its name if it has
    /// one, and its body if it has one. A model under a skin gets a pose
    /// of its own, at rest, and a [`Rig`]. Nothing is committed here.
    pub(crate) fn build(
        index: &Index,
        scene: &mut Scene,
        physics: &mut Physics,
        world: &mut World,
    ) -> Result<(), ludus_scene::Error> {
        const LACKS: &str = "scene index names an entry it lacks";
        let mut geometries = Vec::new();
        for hash in &index.geometries {
            geometries.push(scene.geometry_asset(*hash)?);
        }
        let mut textures = Vec::new();
        for hash in &index.textures {
            textures.push(scene.texture_asset(*hash)?);
        }
        let mut materials = Vec::new();
        for material in &index.materials {
            let texture = match material.texture {
                Some(at) => Some(*at_index(&textures, at).ok_or(ludus_scene::Error::Protocol(LACKS))?),
                None => None,
            };
            materials.push(scene.material(material.base_colour, texture)?);
        }
        scene.set_environment(&Environment { radiance: index.environment })?;
        if let Some(sun) = &index.sun {
            scene.set_sun(&Sun { direction: sun.direction, irradiance: sun.irradiance })?;
        }
        if let Some(camera) = &index.camera {
            let view = View {
                origin: Vec3::from(camera.origin),
                rotation: Quat::from_array(camera.rotation),
                field_of_view: camera.field_of_view,
                aspect: camera.aspect,
            };
            scene.set_camera(&view.camera())?;
            world.insert_resource(view);
        }
        let skins: Vec<std::sync::Arc<index::Skin>> = index.skins.iter().cloned().map(std::sync::Arc::new).collect();
        for model in &index.models {
            let (Some(geometry), Some(material)) =
                (at_index(&geometries, model.geometry), at_index(&materials, model.material))
            else {
                return Err(ludus_scene::Error::Protocol(LACKS));
            };
            let transform = Transform {
                translation: Vec3::from(model.translation),
                rotation: Quat::from_array(model.rotation),
                scale: Vec3::from(model.scale),
            };
            let mut entity = match model.skin {
                None => {
                    let drawn = scene.model(*geometry, *material, placement(&transform))?;
                    world.spawn((transform, Drawn::new(drawn, &transform)))
                }
                Some(skin_index) => {
                    let skin = at_index(&skins, skin_index).ok_or(ludus_scene::Error::Protocol(LACKS))?;
                    let pose = scene.pose(&joint_rows(skin, &[]))?;
                    let drawn = scene.skinned(*geometry, *material, pose, placement(&transform))?;
                    world.spawn((transform, Rig::new(drawn, pose, skin.clone(), skin_index, &transform)))
                }
            };
            if !model.name.is_empty() {
                entity.insert(Name::new(model.name.clone()));
            }
            if model.body != index::Body::None {
                let body = physics.add(model.body, model.shape, &transform);
                if let Some(body) = body {
                    entity.insert(body);
                }
            }
        }
        Ok(())
    }
}
