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

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

fn clamp_unit(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

fn clamp_emissive(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1e6)
    } else {
        0.0
    }
}

fn clamp_normal_scale(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-fresco_3d::MAX_NORMAL_SCALE, fresco_3d::MAX_NORMAL_SCALE)
    } else {
        1.0
    }
}

/// Canonical, hashable representation of a clamped, finite [`AtriumMaterial`].
///
/// Two entities with equal `(AssetId<Mesh>, MaterialBatchKey)` produce identical
/// [`fresco_3d::Finish`], reflectance, and bound textures, so opaque and cutout
/// instances can be grouped into a single [`fresco_3d::InBatch`] instanced draw
/// with zero material quantization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MaterialBatchKey {
    base_color_bits: [u32; 4],
    metallic_bits: u32,
    roughness_bits: u32,
    emissive_bits: [u32; 3],
    /// `0` = Opaque, `1` = Cutout, `2` = Blended.
    alpha_kind: u8,
    alpha_cutoff_bits: u32,
    normal_scale_bits: u32,
    occlusion_strength_bits: u32,
    pub base_color_texture: Option<AssetId<Image>>,
    pub metallic_roughness_texture: Option<AssetId<Image>>,
    pub normal_map_texture: Option<AssetId<Image>>,
    pub occlusion_texture: Option<AssetId<Image>>,
    pub emissive_texture: Option<AssetId<Image>>,
}

impl MaterialBatchKey {
    /// Whether surfaces with this material key can be auto-batched into a
    /// single instanced [`fresco_3d::InBatch`] draw.
    ///
    /// Blended (translucent) surfaces stay unbatched so per-instance back-to-front
    /// sorting in `ludus-render` is preserved.
    pub fn is_batchable(&self) -> bool {
        self.alpha_kind != 2
    }

    /// Clamped RGB reflectance triple in `0.0..=1.0`.
    pub fn reflectance(&self) -> [f32; 3] {
        [
            f32::from_bits(self.base_color_bits[0]),
            f32::from_bits(self.base_color_bits[1]),
            f32::from_bits(self.base_color_bits[2]),
        ]
    }

    /// Convert into a clamped, finite [`fresco_3d::Finish`] with resolved retained textures.
    pub fn to_fresco_finish(
        &self,
        metallic_roughness: Option<Arc<Texture>>,
        normal: Option<Arc<Texture>>,
        occlusion: Option<Arc<Texture>>,
        emissive_texture: Option<Arc<Texture>>,
    ) -> Finish {
        let alpha = match self.alpha_kind {
            0 => Alpha::Opaque,
            1 => Alpha::Cut(f32::from_bits(self.alpha_cutoff_bits)),
            _ => Alpha::Blended,
        };
        Finish {
            metallic: f32::from_bits(self.metallic_bits),
            roughness: f32::from_bits(self.roughness_bits),
            metallic_roughness,
            normal,
            normal_scale: f32::from_bits(self.normal_scale_bits),
            occlusion,
            occlusion_strength: f32::from_bits(self.occlusion_strength_bits),
            emissive: [
                f32::from_bits(self.emissive_bits[0]),
                f32::from_bits(self.emissive_bits[1]),
                f32::from_bits(self.emissive_bits[2]),
            ],
            emissive_texture,
            opacity: f32::from_bits(self.base_color_bits[3]),
            alpha,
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

    /// Canonical clamped hash key used for auto-instancing and per-frame
    /// material/texture deduplication.
    pub fn batch_key(&self) -> MaterialBatchKey {
        let (alpha_kind, alpha_cutoff) = match self.alpha {
            AtriumAlpha::Opaque => (0u8, 0.0f32),
            AtriumAlpha::Cutout(cut) => (1u8, clamp_unit(cut, 0.5)),
            AtriumAlpha::Blended => (2u8, 0.0f32),
        };
        MaterialBatchKey {
            base_color_bits: [
                canonical_f32_bits(clamp_unit(self.base_color[0], 0.8)),
                canonical_f32_bits(clamp_unit(self.base_color[1], 0.8)),
                canonical_f32_bits(clamp_unit(self.base_color[2], 0.8)),
                canonical_f32_bits(clamp_unit(self.base_color[3], 1.0)),
            ],
            metallic_bits: canonical_f32_bits(clamp_unit(self.metallic, 0.0)),
            roughness_bits: canonical_f32_bits(clamp_unit(self.roughness, 0.5)),
            emissive_bits: [
                canonical_f32_bits(clamp_emissive(self.emissive[0])),
                canonical_f32_bits(clamp_emissive(self.emissive[1])),
                canonical_f32_bits(clamp_emissive(self.emissive[2])),
            ],
            alpha_kind,
            alpha_cutoff_bits: canonical_f32_bits(alpha_cutoff),
            normal_scale_bits: canonical_f32_bits(clamp_normal_scale(self.normal_scale)),
            occlusion_strength_bits: canonical_f32_bits(clamp_unit(self.occlusion_strength, 1.0)),
            base_color_texture: self.base_color_texture.as_ref().map(Handle::id),
            metallic_roughness_texture: self.metallic_roughness_texture.as_ref().map(Handle::id),
            normal_map_texture: self.normal_map_texture.as_ref().map(Handle::id),
            occlusion_texture: self.occlusion_texture.as_ref().map(Handle::id),
            emissive_texture: self.emissive_texture.as_ref().map(Handle::id),
        }
    }

    /// Whether this material can participate in auto-instancing.
    pub fn is_batchable(&self) -> bool {
        !matches!(self.alpha, AtriumAlpha::Blended)
    }

    /// Convert to a clamped, finite [`fresco_3d::Finish`] with resolved retained textures.
    pub fn to_fresco_finish(
        &self,
        metallic_roughness: Option<Arc<Texture>>,
        normal: Option<Arc<Texture>>,
        occlusion: Option<Arc<Texture>>,
        emissive_texture: Option<Arc<Texture>>,
    ) -> Finish {
        self.batch_key()
            .to_fresco_finish(metallic_roughness, normal, occlusion, emissive_texture)
    }

    /// Clamped RGB reflectance triple in `0.0..=1.0`.
    pub fn reflectance(&self) -> [f32; 3] {
        self.batch_key().reflectance()
    }
}
