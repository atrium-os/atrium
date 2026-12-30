//! Renderer-agnostic Atrium PBR material component for Bevy 3D entities.

use bevy::prelude::*;
use fresco_3d::{Alpha, Finish, Texture};
use std::sync::Arc;

/// Alpha handling mode mapped directly to [`fresco_3d::Alpha`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AtriumAlpha {
    /// Fully opaque surface written to depth pre-pass and shadow maps.
    Opaque,
    /// Alpha-tested cutout surface discarding fragments with alpha `< cutoff`.
    Cutout(f32),
    /// Alpha-blended translucent surface sorted farthest-first.
    Blended,
}

impl Default for AtriumAlpha {
    fn default() -> Self {
        Self::Opaque
    }
}

/// Retained PBR surface material attached to a Bevy entity alongside `Mesh3d`
/// and `Transform` for direct translation into [`fresco_3d::Finish`].
#[derive(Component, Debug, Clone)]
pub struct AtriumMaterial {
    /// Linear RGBA base colour (`[r, g, b, alpha]` in `0.0..=1.0`, matching
    /// `fresco_3d::Matter::base` linear reflectance space). Use [`Self::srgba_to_linear`]
    /// to convert sRGB values.
    pub base_color: [f32; 4],
    /// Metallic factor in `0.0..=1.0`.
    pub metallic: f32,
    /// Perceptual roughness in `0.0..=1.0`.
    pub roughness: f32,
    /// Linear emissive radiance in `0.0..=1e6`.
    pub emissive: [f32; 3],
    /// Alpha handling mode.
    pub alpha: AtriumAlpha,
    /// Optional RGBA8 base colour texture handle in Bevy `Assets<Image>`.
    pub base_color_texture: Option<Handle<Image>>,
    /// Optional metallic-roughness texture handle.
    pub metallic_roughness_texture: Option<Handle<Image>>,
    /// Optional tangent-space normal map handle.
    pub normal_map_texture: Option<Handle<Image>>,
    /// Normal map scale factor (clamped to `[-16.0, 16.0]`).
    pub normal_scale: f32,
    /// Optional ambient occlusion texture handle.
    pub occlusion_texture: Option<Handle<Image>>,
    /// Occlusion strength in `0.0..=1.0`.
    pub occlusion_strength: f32,
    /// Optional emissive texture handle.
    pub emissive_texture: Option<Handle<Image>>,
}

impl Default for AtriumMaterial {
    fn default() -> Self {
        Self {
            base_color: [0.8, 0.8, 0.8, 1.0],
            metallic: 0.0,
            roughness: 0.5,
            emissive: [0.0; 3],
            alpha: AtriumAlpha::Opaque,
            base_color_texture: None,
            metallic_roughness_texture: None,
            normal_map_texture: None,
            normal_scale: 1.0,
            occlusion_texture: None,
            occlusion_strength: 1.0,
            emissive_texture: None,
        }
    }
}

impl AtriumMaterial {
    /// Construct a simple PBR material with linear RGBA base colour, metallic, and roughness.
    pub fn pbr(base_color: [f32; 4], metallic: f32, roughness: f32) -> Self {
        Self {
            base_color,
            metallic,
            roughness,
            ..Default::default()
        }
    }

    /// Convert an sRGB RGBA tuple (`0.0..=1.0`) into linear RGBA suitable for
    /// [`Self::base_color`], matching Bevy's `Color::srgba(...).to_linear()`.
    pub fn srgba_to_linear(srgba: [f32; 4]) -> [f32; 4] {
        let lin = Color::srgba(srgba[0], srgba[1], srgba[2], srgba[3]).to_linear();
        let clamp = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        [
            clamp(lin.red),
            clamp(lin.green),
            clamp(lin.blue),
            clamp(lin.alpha),
        ]
    }

    /// Convert to a clamped, finite [`fresco_3d::Finish`] with resolved retained textures.
    pub fn to_fresco_finish(
        &self,
        metallic_roughness: Option<Arc<Texture>>,
        normal: Option<Arc<Texture>>,
        occlusion: Option<Arc<Texture>>,
        emissive_texture: Option<Arc<Texture>>,
    ) -> Finish {
        let clamp_unit = |v: f32, fallback: f32| -> f32 {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                fallback
            }
        };
        let clamp_emissive = |v: f32| -> f32 {
            if v.is_finite() {
                v.clamp(0.0, 1e6)
            } else {
                0.0
            }
        };
        let alpha = match self.alpha {
            AtriumAlpha::Opaque => Alpha::Opaque,
            AtriumAlpha::Cutout(cut) => Alpha::Cut(clamp_unit(cut, 0.5)),
            AtriumAlpha::Blended => Alpha::Blended,
        };
        let normal_scale = if self.normal_scale.is_finite() {
            self.normal_scale
                .clamp(-fresco_3d::MAX_NORMAL_SCALE, fresco_3d::MAX_NORMAL_SCALE)
        } else {
            1.0
        };
        Finish {
            metallic: clamp_unit(self.metallic, 0.0),
            roughness: clamp_unit(self.roughness, 0.5),
            metallic_roughness,
            normal,
            normal_scale,
            occlusion,
            occlusion_strength: clamp_unit(self.occlusion_strength, 1.0),
            emissive: [
                clamp_emissive(self.emissive[0]),
                clamp_emissive(self.emissive[1]),
                clamp_emissive(self.emissive[2]),
            ],
            emissive_texture,
            opacity: clamp_unit(self.base_color[3], 1.0),
            alpha,
        }
    }

    /// Clamped RGB reflectance triple in `0.0..=1.0`.
    pub fn reflectance(&self) -> [f32; 3] {
        let clamp = |v: f32| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.8 };
        [
            clamp(self.base_color[0]),
            clamp(self.base_color[1]),
            clamp(self.base_color[2]),
        ]
    }
}
