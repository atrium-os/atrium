//! What a level's text says, as the scene takes it: as `ludus-cook` cooks
//! it, for what an editor shows without a cook.

use ludus::prelude::*;
use ludus_level::{Change, Level, Light, View as Seen};
use ludus_scene::{Finish, Light as Lamp, Sun};

fn way(of: [f32; 3]) -> [f32; 3] {
    Vec3::from(of).normalize_or_zero().to_array()
}

/// A light, if a scene holds one like it.
pub fn lamp(light: &Light) -> Option<Lamp> {
    let (spot, direction, cone, shadow) = match &light.spot {
        None => (0, [0.0; 3], [0.0; 2], 0),
        Some(spot) => (1, way(spot.towards), spot.cone.map(f32::to_radians), u32::from(spot.shadow)),
    };
    let lamp = Lamp { position: light.at, power: light.power, range: light.range, spot, direction, cone, shadow };
    let narrow = shadow == 0 || cone[1] <= fresco_3d::MAX_SHADOW_CONE;
    (lamp.valid() && narrow).then_some(lamp)
}

pub fn sun(level: &Level) -> Option<Sun> {
    level.sun.as_ref().map(|sun| Sun { direction: way(sun.from), irradiance: sun.irradiance })
}

pub fn view(seen: &Seen) -> View {
    let (at, to) = (Vec3::from(seen.at), Vec3::from(seen.look_at));
    let back = (at - to).normalize_or_zero();
    // Level with the ground; straight up or down, with -z at the top.
    let up = if back.y.abs() > 0.9999 { Vec3::NEG_Z } else { Vec3::Y };
    let right = up.cross(back).normalize_or_zero();
    let turn = Quat::from_mat3(&ludus::bevy_math::Mat3::from_cols(right, back.cross(right), back));
    View { origin: at, rotation: turn.normalize(), field_of_view: seen.field_of_view.to_radians(), aspect: seen.aspect }
}

/// `finish` and its base colour with what `is` says of them.
pub fn finish(mut finish: Finish, colour: [f32; 3], is: &Change) -> ([f32; 3], Finish) {
    finish.metallic = is.metallic.unwrap_or(finish.metallic);
    finish.roughness = is.roughness.unwrap_or(finish.roughness);
    finish.emissive = is.emissive.unwrap_or(finish.emissive);
    if finish.alpha != ludus_scene::Alpha::Opaque {
        finish.opacity = is.opacity.unwrap_or(finish.opacity);
    }
    (is.colour.unwrap_or(colour), finish)
}
