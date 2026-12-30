//! A cooked level becomes entities, bodies and a scene.

use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3};
use bevy_transform::components::Transform;
use ludus_scene::index::{self, Index};
use ludus_scene::{Environment, Scene, Sun};

use crate::physics::Physics;
use crate::{joint_rows, placement, Drawn, Look, Morph, Rig, View};

pub struct Level;

fn at_index<T>(entries: &[T], at: u32) -> Option<&T> {
    entries.get(usize::try_from(at).ok()?)
}

/// The level's lights in the scene, in the order of its index.
#[derive(Resource, Clone, Debug, Default)]
pub struct Lamps(pub Vec<ludus_scene::Lamp>);

/// A light of the level, an entity without a name: a game finds it by where
/// it is. What the game writes to `light` the next frame sends, once.
#[derive(Component, Clone, Debug)]
pub struct Shine {
    pub light: ludus_scene::Light,
    pub(crate) lamp: ludus_scene::Lamp,
    /// What the worker has.
    pub(crate) sent: ludus_scene::Light,
}

/// The level's textures in the scene, in the order of its index.
#[derive(Resource, Clone, Debug, Default)]
pub struct Textures(pub Vec<ludus_scene::Texture>);

/// A finish of an index as the scene takes it, with the index's textures
/// as they are in the scene.
pub fn finish_of(finish: &index::Finish, textures: &[ludus_scene::Texture]) -> Result<ludus_scene::Finish, ludus_scene::Error> {
    let named = |at: Option<u32>| match at {
        Some(at) => at_index(textures, at).copied().map(Some).ok_or(ludus_scene::Error::Protocol(LACKS)),
        None => Ok(None),
    };
    Ok(ludus_scene::Finish {
        metallic: finish.metallic,
        roughness: finish.roughness,
        measures: named(finish.measures)?,
        normal: named(finish.normal)?,
        normal_scale: finish.normal_scale,
        occlusion: named(finish.occlusion)?,
        occlusion_strength: finish.occlusion_strength,
        emissive: finish.emissive,
        emissive_texture: named(finish.emissive_texture)?,
        opacity: finish.opacity,
        alpha: finish.alpha,
    })
}
const LACKS: &str = "scene index names an entry it lacks";

impl Level {
    /// Name every asset of `index` to the worker, place every model, and
    /// spawn an entity for each with its `Transform`, its name if it has
    /// one, and its body if it has one. A model under a skin gets a pose
    /// of its own, at rest, and a [`Rig`]. A model whose material has a
    /// look is drawn by that stage, and gets a [`Look`] with the level's
    /// numbers. A model whose mesh has targets gets a [`Morph`] at the
    /// level's weights. Nothing is committed here.
    pub(crate) fn build(
        index: &Index,
        scene: &mut Scene,
        physics: &mut Physics,
        world: &mut World,
    ) -> Result<(), ludus_scene::Error> {
        let mut geometries = Vec::new();
        for hash in &index.geometries {
            geometries.push(scene.geometry_asset(*hash)?);
        }
        let mut textures = Vec::new();
        for hash in &index.textures {
            textures.push(scene.texture_asset(*hash)?);
        }
        // Each material's finish, found once: by the material's place.
        let mut finishes: Vec<Option<&index::Finish>> = vec![None; index.materials.len()];
        for finish in &index.finishes {
            let slot = usize::try_from(finish.material).ok().and_then(|at| finishes.get_mut(at));
            *slot.ok_or(ludus_scene::Error::Protocol(LACKS))? = Some(finish);
        }
        let mut materials = Vec::new();
        for material in &index.materials {
            let texture = match material.texture {
                Some(at) => Some(*at_index(&textures, at).ok_or(ludus_scene::Error::Protocol(LACKS))?),
                None => None,
            };
            let made = match finishes.get(materials.len()).copied().flatten() {
                Some(finish) => {
                    let finish = finish_of(finish, &textures)?;
                    scene.finish(material.base_colour, texture, &finish)?
                }
                None => scene.material(material.base_colour, texture)?,
            };
            materials.push((made, None));
        }
        let mut stages: Vec<([u8; 32], ludus_scene::Stage)> = Vec::new();
        for look in &index.looks {
            let (Some(material), Some(slot)) =
                (at_index(&index.materials, look.material), usize::try_from(look.material).ok().and_then(|at| materials.get_mut(at)))
            else {
                return Err(ludus_scene::Error::Protocol(LACKS));
            };
            let stage = match stages.iter().find(|(hash, _)| *hash == look.stage) {
                Some((_, stage)) => *stage,
                None => {
                    let stage = scene.stage_asset(look.stage)?;
                    stages.push((look.stage, stage));
                    stage
                }
            };
            let texture = match material.texture {
                Some(at) => Some(*at_index(&textures, at).ok_or(ludus_scene::Error::Protocol(LACKS))?),
                None => None,
            };
            let staged = scene.staged(material.base_colour, texture, stage, look.own)?;
            *slot = (staged.material(), Some(Look::new(staged, look.own)));
        }
        scene.set_environment(&Environment { radiance: index.environment })?;
        if let Some(sun) = &index.sun {
            scene.set_sun(&Sun { direction: sun.direction, irradiance: sun.irradiance })?;
        }
        let lamps = index.lights.iter().map(|light| scene.light(light)).collect::<Result<Vec<_>, _>>()?;
        for (light, lamp) in index.lights.iter().zip(&lamps) {
            world.spawn(Shine { light: light.clone(), lamp: *lamp, sent: light.clone() });
        }
        world.insert_resource(Lamps(lamps));
        world.insert_resource(Textures(textures));
        if let Some(camera) = &index.camera {
            let view = View {
                origin: Vec3::from(camera.origin),
                rotation: Quat::from_array(camera.rotation),
                field_of_view: camera.field_of_view,
                aspect: camera.aspect,
            };
            scene.set_camera(&view.camera())?;
            world.insert_resource(view);
        } else {
            // A scene is seen from somewhere. No `View` says that the game
            // has yet to choose, with a [`View`] of its own.
            let first = View { origin: Vec3::new(0.0, 2.0, 8.0), rotation: Quat::IDENTITY, field_of_view: 0.7, aspect: 16.0 / 9.0 };
            scene.set_camera(&first.camera())?;
        }
        let skins: Vec<std::sync::Arc<index::Skin>> = index.skins.iter().cloned().map(std::sync::Arc::new).collect();
        // Each morph's targets, their names, and its place, by the geometry.
        let mut morphs = std::collections::HashMap::new();
        for (at, morph) in (0u32..).zip(&index.morphs.morphs) {
            let names: std::sync::Arc<[String]> = morph.names.clone().into();
            morphs.insert(morph.geometry, (at, scene.targets_asset(morph.targets)?, names));
        }
        let standing: std::collections::HashMap<u32, &[f32]> =
            index.morphs.standing.iter().map(|(model, weights)| (*model, weights.as_slice())).collect();
        for (at, model) in (0u32..).zip(&index.models) {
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
            // A mesh with targets is drawn by a morph of the model's own.
            let morph = match morphs.get(&model.geometry) {
                Some((index, targets, names)) => {
                    let rest = standing.get(&at).map_or_else(|| vec![0.0; names.len()], |weights| weights.to_vec());
                    let morph = scene.morph(*geometry, *targets, &rest)?;
                    Some(Morph::new(morph, names.clone(), *index, rest))
                }
                None => None,
            };
            let geometry = &morph.as_ref().map_or(*geometry, |morph| morph.morph.geometry());
            let mut entity = match model.skin {
                None => {
                    let drawn = scene.model(*geometry, material.0, placement(&transform))?;
                    let mut entity = world.spawn((transform, Drawn::new(drawn, &transform)));
                    if let Some(look) = material.1 {
                        entity.insert(look);
                    }
                    entity
                }
                Some(skin_index) => {
                    let skin = at_index(&skins, skin_index).ok_or(ludus_scene::Error::Protocol(LACKS))?;
                    let pose = scene.pose(&joint_rows(skin, &[]))?;
                    let drawn = scene.skinned(*geometry, material.0, pose, placement(&transform))?;
                    world.spawn((transform, Rig::new(drawn, pose, skin.clone(), skin_index, &transform)))
                }
            };
            if let Some(morph) = morph {
                entity.insert(morph);
            }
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
