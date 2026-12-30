//! Renderer-agnostic high-overdraw 3D architectural stress scene (`bevy/3d_api`).
//!
//! Spawns concentric multi-layer stone/metal cloister arches, distinct PBR
//! materials, alpha-cutout foliage/lattice panels, translucent stained-glass
//! panes, articulated spinning statues, clustered dynamic point/spot lights,
//! and an optional external glTF/GLB asset (`--gltf`).
//!
//! All scene entities carry renderer-agnostic `BenchMaterial` descriptors so
//! `desktop` materializes them into `StandardMaterial` while `atrium-native`
//! (`bevy-atrium`) translates the exact same ECS world straight into
//! `fresco-3d` records.

use std::f32::consts::TAU;

use bevy::asset::RenderAssetUsages;
use bevy::prelude::*;
use wgpu_types::{Extent3d, TextureDimension, TextureFormat};

use crate::camera::{flythrough_transform, BenchCamera};
use crate::config::BenchConfig;
use crate::metrics::BenchMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchAlpha {
    Opaque,
    Cutout,
    Translucent,
}

/// Renderer-agnostic material specification attached to every procedural mesh.
#[derive(Component, Debug, Clone)]
#[allow(dead_code)]
pub struct BenchMaterial {
    pub palette_idx: usize,
    pub base_color: [f32; 4],
    pub metallic: f32,
    pub roughness: f32,
    pub emissive: [f32; 3],
    pub alpha: BenchAlpha,
    pub double_sided: bool,
}

#[derive(Component)]
pub struct AnimatedStatue {
    pub base_pos: Vec3,
    pub phase: f32,
    pub spin_speed: f32,
    pub bob_amp: f32,
}

#[derive(Component)]
pub struct OrbitingLight {
    pub radius: f32,
    pub height: f32,
    pub phase: f32,
    pub angular_speed: f32,
}

#[derive(Resource, Debug, Clone, Default)]
pub struct SceneStats {
    pub opaque_meshes: u32,
    pub cutout_meshes: u32,
    pub translucent_meshes: u32,
    pub unique_materials: usize,
    pub point_lights: u32,
    pub spot_lights: u32,
    pub estimated_triangles: u64,
}

/// Deterministic palette of distinct PBR materials (stone, bronze, brushed steel,
/// terracotta, cobalt glaze, marble, emissive lanterns, alpha-cutout ivy, glass).
pub fn build_material_palette(count: usize) -> Vec<BenchMaterial> {
    let mut out = Vec::with_capacity(count.max(3));
    for i in 0..count.max(3) {
        let t = (i as f32) / (count.max(3) as f32);
        let hue = (t * 6.0) % 6.0;
        let (r, g, b) = hsv_to_rgb(hue, 0.35 + 0.45 * ((i * 7 % 11) as f32 / 10.0), 0.72);
        let metallic = if i % 3 == 0 { 0.82 } else { 0.08 + 0.15 * ((i % 4) as f32) };
        let roughness = (0.18 + 0.72 * ((i * 5 % 9) as f32 / 8.0)).clamp(0.12, 0.95);
        out.push(BenchMaterial {
            palette_idx: i,
            base_color: [r, g, b, 1.0],
            metallic,
            roughness,
            emissive: [0.0, 0.0, 0.0],
            alpha: BenchAlpha::Opaque,
            double_sided: false,
        });
    }
    out
}

fn hsv_to_rgb(h6: f32, s: f32, v: f32) -> (f32, f32, f32) {
    let c = v * s;
    let x = c * (1.0 - ((h6 % 2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h6 < 1.0 {
        (c, x, 0.0)
    } else if h6 < 2.0 {
        (x, c, 0.0)
    } else if h6 < 3.0 {
        (0.0, c, x)
    } else if h6 < 4.0 {
        (0.0, x, c)
    } else if h6 < 5.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (r1 + m, g1 + m, b1 + m)
}

/// Procedural RGBA8 checker/masonry texture (avoids needing external image files).
#[cfg_attr(not(any(feature = "desktop", feature = "atrium-native")), allow(dead_code))]
pub fn make_procedural_albedo_image(seed: usize) -> Image {
    const W: usize = 64;
    const H: usize = 64;
    let mut data = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let brick_row = y / 8;
            let x_shift = if brick_row % 2 == 0 { x } else { (x + 16) % W };
            let mortar = (y % 8 == 0) || (x_shift % 32 == 0);
            let grain = (((x * 17 + y * 31 + seed * 13) & 15) as u8).saturating_mul(2);
            let base = if mortar { 145u8 } else { 215u8.saturating_sub(grain) };
            let idx = (y * W + x) * 4;
            data[idx] = base;
            data[idx + 1] = base.saturating_sub(((seed * 7) % 24) as u8);
            data[idx + 2] = base.saturating_sub(((seed * 11) % 28) as u8);
            data[idx + 3] = 255;
        }
    }
    Image::new(
        Extent3d {
            width: W as u32,
            height: H as u32,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD | RenderAssetUsages::MAIN_WORLD,
    )
}

/// Procedural RGBA8 alpha-cutout foliage/lattice texture (`AlphaMode::Mask(0.5)`).
#[cfg_attr(not(any(feature = "desktop", feature = "atrium-native")), allow(dead_code))]
pub fn make_cutout_foliage_image() -> Image {
    const W: usize = 64;
    const H: usize = 64;
    let mut data = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let fx = (x as f32 / W as f32) * 2.0 - 1.0;
            let fy = (y as f32 / H as f32) * 2.0 - 1.0;
            // Four overlapping leaf lobes + stem -> crisp cutout silhouette.
            let r1 = ((fx - 0.32).powi(2) + (fy - 0.25).powi(2)).sqrt();
            let r2 = ((fx + 0.32).powi(2) + (fy - 0.25).powi(2)).sqrt();
            let r3 = ((fx - 0.28).powi(2) + (fy + 0.30).powi(2)).sqrt();
            let r4 = ((fx + 0.28).powi(2) + (fy + 0.30).powi(2)).sqrt();
            let stem = fx.abs() < 0.06 && fy.abs() < 0.85;
            let inside = r1 < 0.42 || r2 < 0.42 || r3 < 0.40 || r4 < 0.40 || stem;
            let idx = (y * W + x) * 4;
            let shade = (110.0 + 75.0 * (1.0 - (fx.abs() + fy.abs()) * 0.35)).clamp(60.0, 210.0) as u8;
            data[idx] = shade / 3;
            data[idx + 1] = shade;
            data[idx + 2] = shade / 4;
            data[idx + 3] = if inside { 255 } else { 0 };
        }
    }
    Image::new(
        Extent3d {
            width: W as u32,
            height: H as u32,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::RENDER_WORLD | RenderAssetUsages::MAIN_WORLD,
    )
}

#[cfg(feature = "desktop")]
#[derive(Resource)]
pub struct DesktopMaterialBank {
    pub opaque: Vec<Handle<StandardMaterial>>,
    pub cutout: Handle<StandardMaterial>,
    pub translucent: Handle<StandardMaterial>,
    pub emissive: Handle<StandardMaterial>,
}

/// Optional offscreen render target handle used in `--headless` desktop mode.
#[derive(Resource, Default)]
#[allow(dead_code)]
pub struct HeadlessTarget {
    pub image: Option<Handle<Image>>,
}

#[cfg(feature = "atrium-native")]
struct AtriumMaterialBank {
    opaque: Vec<bevy_atrium::AtriumMaterial>,
    cutout: bevy_atrium::AtriumMaterial,
    translucent: bevy_atrium::AtriumMaterial,
    emissive: bevy_atrium::AtriumMaterial,
}

#[cfg_attr(not(any(feature = "desktop", feature = "atrium-native")), allow(unused_mut, unused_variables))]
pub fn setup_scene(
    mut commands: Commands,
    cfg: Res<BenchConfig>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut images: ResMut<Assets<Image>>,
    mut stats: ResMut<SceneStats>,
    mut headless_target: ResMut<HeadlessTarget>,
    #[cfg(feature = "desktop")] mut std_materials: ResMut<Assets<StandardMaterial>>,
    #[cfg(feature = "desktop")] asset_server: Res<AssetServer>,
) {
    let palette = build_material_palette(cfg.preset.material_count());

    #[cfg(any(feature = "desktop", feature = "atrium-native"))]
    let (albedo_textures, cutout_tex) = {
        let mut textures = Vec::with_capacity(6);
        for s in 0..6 {
            textures.push(images.add(make_procedural_albedo_image(s)));
        }
        let cutout_tex = images.add(make_cutout_foliage_image());
        (textures, cutout_tex)
    };

    #[cfg(feature = "desktop")]
    let bank = {
        let opaque: Vec<Handle<StandardMaterial>> = palette
            .iter()
            .enumerate()
            .map(|(i, m)| {
                std_materials.add(StandardMaterial {
                    base_color: Color::srgba(
                        m.base_color[0],
                        m.base_color[1],
                        m.base_color[2],
                        m.base_color[3],
                    ),
                    base_color_texture: Some(albedo_textures[i % albedo_textures.len()].clone()),
                    metallic: m.metallic,
                    perceptual_roughness: m.roughness,
                    ..default()
                })
            })
            .collect();
        let cutout = std_materials.add(StandardMaterial {
            base_color: Color::WHITE,
            base_color_texture: Some(cutout_tex.clone()),
            alpha_mode: AlphaMode::Mask(0.5),
            perceptual_roughness: 0.72,
            cull_mode: None,
            double_sided: true,
            ..default()
        });
        let translucent = std_materials.add(StandardMaterial {
            base_color: Color::srgba(0.28, 0.68, 0.92, 0.34),
            metallic: 0.05,
            perceptual_roughness: 0.08,
            alpha_mode: AlphaMode::Blend,
            cull_mode: None,
            double_sided: true,
            ..default()
        });
        let emissive = std_materials.add(StandardMaterial {
            base_color: Color::srgb(1.0, 0.92, 0.75),
            emissive: LinearRgba::rgb(4.5, 3.2, 1.8),
            perceptual_roughness: 0.25,
            ..default()
        });
        DesktopMaterialBank {
            opaque,
            cutout,
            translucent,
            emissive,
        }
    };

    #[cfg(feature = "atrium-native")]
    let atrium_bank = {
        use bevy_atrium::{AtriumAlpha, AtriumMaterial};
        let opaque: Vec<AtriumMaterial> = palette
            .iter()
            .enumerate()
            .map(|(i, m)| AtriumMaterial {
                base_color: AtriumMaterial::srgba_to_linear(m.base_color),
                metallic: m.metallic,
                roughness: m.roughness,
                emissive: m.emissive,
                alpha: AtriumAlpha::Opaque,
                base_color_texture: Some(albedo_textures[i % albedo_textures.len()].clone()),
                ..default()
            })
            .collect();
        let cutout = AtriumMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            metallic: 0.0,
            roughness: 0.72,
            alpha: AtriumAlpha::Cutout(0.5),
            base_color_texture: Some(cutout_tex.clone()),
            ..default()
        };
        let translucent = AtriumMaterial {
            base_color: AtriumMaterial::srgba_to_linear([0.28, 0.68, 0.92, 0.34]),
            metallic: 0.05,
            roughness: 0.08,
            alpha: AtriumAlpha::Blended,
            ..default()
        };
        let emissive = AtriumMaterial {
            base_color: AtriumMaterial::srgba_to_linear([1.0, 0.92, 0.75, 1.0]),
            metallic: 0.0,
            roughness: 0.25,
            emissive: [4.5, 3.2, 1.8],
            alpha: AtriumAlpha::Opaque,
            ..default()
        };
        AtriumMaterialBank {
            opaque,
            cutout,
            translucent,
            emissive,
        }
    };

    // Shared procedural meshes (with realistic triangle counts for vertex/raster pressure).
    let floor_mesh = meshes.add(Plane3d::default().mesh().size(140.0, 140.0).subdivisions(16));
    let column_mesh = meshes.add(Cylinder::new(0.42, 6.2).mesh().resolution(24).segments(4));
    let lintel_mesh = meshes.add(Cuboid::new(2.8, 0.85, 0.72));
    let wall_mesh = meshes.add(Cuboid::new(2.6, 4.2, 0.35));
    let statue_mesh = meshes.add(Torus::new(0.45, 0.95).mesh().minor_resolution(20).major_resolution(32));
    let orb_mesh = meshes.add(Sphere::new(0.55).mesh().ico(3).unwrap_or_else(|_| Sphere::new(0.55).mesh().uv(24, 16)));
    let panel_mesh = meshes.add(Cuboid::new(2.2, 2.4, 0.04));
    let lantern_mesh = meshes.add(Sphere::new(0.18).mesh().uv(12, 8));

    let mut opaque_meshes = 0u32;
    let mut cutout_meshes = 0u32;
    let mut translucent_meshes = 0u32;
    let mut est_tris = 0u64;

    // 1. Courtyard floor.
    {
        let mut e = commands.spawn((
            Mesh3d(floor_mesh),
            Transform::from_xyz(0.0, 0.0, 0.0),
            palette[0].clone(),
        ));
        #[cfg(feature = "desktop")]
        e.insert(MeshMaterial3d(bank.opaque[0].clone()));
        #[cfg(feature = "atrium-native")]
        e.insert(atrium_bank.opaque[0].clone());
        opaque_meshes += 1;
        est_tris += 16 * 16 * 2;
    }

    // 2. Concentric high-overdraw cloister rings (columns, lintels, partial screen walls).
    let layers = cfg.occluder_layers;
    let cols_base = cfg.preset.columns_per_ring();
    for layer in 0..layers {
        let radius = 5.5 + (layer as f32) * 3.4;
        let count = cols_base + layer * 4;
        let height_scale = 1.0 + 0.14 * (layer as f32);
        for k in 0..count {
            let angle = (k as f32 / count as f32) * TAU + (layer as f32) * 0.17;
            let x = radius * angle.cos();
            let z = radius * angle.sin();
            let mat_idx = ((layer as usize) * 5 + (k as usize)) % palette.len();
            let rot = Quat::from_rotation_y(-angle);

            // Column
            {
                let mut e = commands.spawn((
                    Mesh3d(column_mesh.clone()),
                    Transform::from_xyz(x, 3.1 * height_scale, z)
                        .with_rotation(rot)
                        .with_scale(Vec3::new(1.0, height_scale, 1.0)),
                    palette[mat_idx].clone(),
                ));
                #[cfg(feature = "desktop")]
                e.insert(MeshMaterial3d(bank.opaque[mat_idx].clone()));
                #[cfg(feature = "atrium-native")]
                e.insert(atrium_bank.opaque[mat_idx].clone());
                opaque_meshes += 1;
                est_tris += 24 * 4 * 2 + 48;
            }

            // Arch lintel bridging toward the next column
            let mid_angle = angle + (TAU / count as f32) * 0.5;
            let lx = radius * mid_angle.cos();
            let lz = radius * mid_angle.sin();
            let lintel_rot = Quat::from_rotation_y(-mid_angle + std::f32::consts::FRAC_PI_2);
            let lintel_mat = (mat_idx + 3) % palette.len();
            {
                let mut e = commands.spawn((
                    Mesh3d(lintel_mesh.clone()),
                    Transform::from_xyz(lx, 6.2 * height_scale, lz).with_rotation(lintel_rot),
                    palette[lintel_mat].clone(),
                ));
                #[cfg(feature = "desktop")]
                e.insert(MeshMaterial3d(bank.opaque[lintel_mat].clone()));
                #[cfg(feature = "atrium-native")]
                e.insert(atrium_bank.opaque[lintel_mat].clone());
                opaque_meshes += 1;
                est_tris += 12;
            }

            // Alternating solid screen walls create genuine multi-layer occlusion depth.
            if (k + layer) % 2 == 0 {
                let wall_mat = (mat_idx + 7) % palette.len();
                let mut e = commands.spawn((
                    Mesh3d(wall_mesh.clone()),
                    Transform::from_xyz(lx, 2.1 * height_scale, lz)
                        .with_rotation(lintel_rot)
                        .with_scale(Vec3::new(1.0, height_scale * 0.85, 1.0)),
                    palette[wall_mat].clone(),
                ));
                #[cfg(feature = "desktop")]
                e.insert(MeshMaterial3d(bank.opaque[wall_mat].clone()));
                #[cfg(feature = "atrium-native")]
                e.insert(atrium_bank.opaque[wall_mat].clone());
                opaque_meshes += 1;
                est_tris += 12;
            }
        }
    }

    // 3. Alpha-cutout foliage / ivy lattice cards layered inside the cloister corridors.
    let cutout_count = cfg.preset.cutout_panel_count();
    let cutout_mat = BenchMaterial {
        palette_idx: palette.len(),
        base_color: [0.35, 0.72, 0.28, 1.0],
        metallic: 0.0,
        roughness: 0.72,
        emissive: [0.0, 0.0, 0.0],
        alpha: BenchAlpha::Cutout,
        double_sided: true,
    };
    for i in 0..cutout_count {
        let ring = (i % layers.max(1)) as f32;
        let radius = 4.2 + ring * 3.35 + ((i % 3) as f32) * 0.45;
        let angle = (i as f32 / cutout_count.max(1) as f32) * TAU * 3.0;
        let y = 1.6 + ((i * 7 % 5) as f32) * 0.9;
        let mut e = commands.spawn((
            Mesh3d(panel_mesh.clone()),
            Transform::from_xyz(radius * angle.cos(), y, radius * angle.sin())
                .with_rotation(Quat::from_rotation_y(-angle + 0.35)),
            cutout_mat.clone(),
        ));
        #[cfg(feature = "desktop")]
        e.insert(MeshMaterial3d(bank.cutout.clone()));
        #[cfg(feature = "atrium-native")]
        e.insert(atrium_bank.cutout.clone());
        cutout_meshes += 1;
        est_tris += 12;
    }

    // 4. Translucent stained-glass / water panes (sorted blend pass stressor).
    let trans_count = cfg.preset.translucent_pane_count();
    let trans_mat = BenchMaterial {
        palette_idx: palette.len() + 1,
        base_color: [0.28, 0.68, 0.92, 0.34],
        metallic: 0.05,
        roughness: 0.08,
        emissive: [0.0, 0.0, 0.0],
        alpha: BenchAlpha::Translucent,
        double_sided: true,
    };
    for i in 0..trans_count {
        let radius = 3.2 + ((i % layers.max(1)) as f32) * 3.1;
        let angle = (i as f32 / trans_count.max(1) as f32) * TAU * 2.0 + 0.4;
        let y = 2.4 + ((i % 3) as f32) * 1.1;
        let mut e = commands.spawn((
            Mesh3d(panel_mesh.clone()),
            Transform::from_xyz(radius * angle.cos(), y, radius * angle.sin())
                .with_rotation(Quat::from_rotation_y(-angle)),
            trans_mat.clone(),
        ));
        #[cfg(feature = "desktop")]
        e.insert(MeshMaterial3d(bank.translucent.clone()));
        #[cfg(feature = "atrium-native")]
        e.insert(atrium_bank.translucent.clone());
        translucent_meshes += 1;
        est_tris += 12;
    }

    // 5. Animated high-poly metallic/dielectric statues + central centerpiece.
    let statue_count = cfg.preset.animated_statues();
    for i in 0..statue_count {
        let ring = (i % layers.max(1)) as f32;
        let radius = if i == 0 { 0.0 } else { 3.5 + ring * 3.4 };
        let angle = (i as f32 / statue_count.max(1) as f32) * TAU;
        let base_pos = Vec3::new(radius * angle.cos(), 2.2 + 0.4 * ring, radius * angle.sin());
        let mat_idx = (i as usize * 3 + 1) % palette.len();
        let mesh = if i % 2 == 0 { statue_mesh.clone() } else { orb_mesh.clone() };
        let mut e = commands.spawn((
            Mesh3d(mesh),
            Transform::from_translation(base_pos),
            palette[mat_idx].clone(),
            AnimatedStatue {
                base_pos,
                phase: angle,
                spin_speed: 0.6 + 0.15 * ((i % 5) as f32),
                bob_amp: 0.35,
            },
        ));
        #[cfg(feature = "desktop")]
        e.insert(MeshMaterial3d(bank.opaque[mat_idx].clone()));
        #[cfg(feature = "atrium-native")]
        e.insert(atrium_bank.opaque[mat_idx].clone());
        opaque_meshes += 1;
        est_tris += if i % 2 == 0 { 20 * 32 * 2 } else { 1280 };
    }

    // 6. Sun directional light + clustered dynamic point lights + shadow-casting spot lights.
    commands.insert_resource(GlobalAmbientLight {
        color: Color::srgb(0.68, 0.74, 0.85),
        brightness: 220.0,
        ..default()
    });
    commands.spawn((
        DirectionalLight {
            illuminance: 18_000.0,
            shadow_maps_enabled: true,
            ..default()
        },
        Transform::from_xyz(18.0, 28.0, 14.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    let spot_count = (cfg.lights / 6).min(4);
    let point_count = cfg.lights.saturating_sub(spot_count);
    let emissive_mat = BenchMaterial {
        palette_idx: palette.len() + 2,
        base_color: [1.0, 0.92, 0.75, 1.0],
        metallic: 0.0,
        roughness: 0.25,
        emissive: [4.5, 3.2, 1.8],
        alpha: BenchAlpha::Opaque,
        double_sided: false,
    };
    for i in 0..point_count {
        let ring = (i % layers.max(1)) as f32;
        let radius = 3.8 + ring * 3.2;
        let phase = (i as f32 / point_count.max(1) as f32) * TAU;
        let height = 2.6 + ((i % 4) as f32) * 1.1;
        let (r, g, b) = hsv_to_rgb(((i as f32) * 0.618 * 6.0) % 6.0, 0.55, 1.0);
        let mut e = commands.spawn((
            PointLight {
                color: Color::srgb(r, g, b),
                intensity: 120_000.0,
                range: 14.0,
                shadow_maps_enabled: false,
                ..default()
            },
            Mesh3d(lantern_mesh.clone()),
            Transform::from_xyz(radius * phase.cos(), height, radius * phase.sin()),
            emissive_mat.clone(),
            OrbitingLight {
                radius,
                height,
                phase,
                angular_speed: if i % 2 == 0 { 0.45 } else { -0.35 },
            },
        ));
        #[cfg(feature = "desktop")]
        e.insert(MeshMaterial3d(bank.emissive.clone()));
        #[cfg(feature = "atrium-native")]
        e.insert(atrium_bank.emissive.clone());
        opaque_meshes += 1;
        est_tris += 12 * 8 * 2;
    }

    for i in 0..spot_count {
        let angle = (i as f32 / spot_count.max(1) as f32) * TAU + 0.5;
        let pos = Vec3::new(10.0 * angle.cos(), 11.0, 10.0 * angle.sin());
        commands.spawn((
            SpotLight {
                color: Color::srgb(1.0, 0.94, 0.84),
                intensity: 480_000.0,
                range: 30.0,
                outer_angle: 0.72,
                inner_angle: 0.35,
                shadow_maps_enabled: true,
                ..default()
            },
            Transform::from_translation(pos).looking_at(Vec3::new(0.0, 1.0, 0.0), Vec3::Y),
        ));
    }

    // 7. Optional external glTF/GLB stress scene (e.g., Intel New Sponza / Bistro).
    #[cfg(feature = "desktop")]
    if let Some(ref gltf_path) = cfg.gltf_path {
        let scene_handle: Handle<WorldAsset> =
            asset_server.load(GltfAssetLabel::Scene(0).from_asset(gltf_path.clone()));
        commands.spawn((WorldAssetRoot(scene_handle), Transform::IDENTITY));
    }

    // 8. Primary 3D camera (windowed or headless offscreen image target).
    let outer_radius = 6.0 + (cfg.occluder_layers as f32) * 3.4;
    let init_tf = flythrough_transform(0, outer_radius);
    let (yaw, pitch, _) = init_tf.rotation.to_euler(EulerRot::YXZ);

    let mut cam_entity = commands.spawn((
        Camera3d::default(),
        init_tf,
        BenchCamera {
            yaw,
            pitch,
            mode: cfg.mode,
        },
    ));
    #[cfg(feature = "desktop")]
    if cfg.headless {
        let target_img = Image::new_target_texture(
            cfg.width,
            cfg.height,
            TextureFormat::Rgba8UnormSrgb,
            None,
        );
        let handle = images.add(target_img);
        headless_target.image = Some(handle.clone());
        cam_entity.insert(bevy::camera::RenderTarget::Image(handle.into()));
    }
    #[cfg(not(feature = "desktop"))]
    let _ = (&mut cam_entity, &mut headless_target);

    #[cfg(feature = "desktop")]
    commands.insert_resource(bank);

    *stats = SceneStats {
        opaque_meshes,
        cutout_meshes,
        translucent_meshes,
        unique_materials: palette.len() + 3,
        point_lights: point_count,
        spot_lights: spot_count,
        estimated_triangles: est_tris,
    };
}

/// Deterministic animation update driven by frame index so Frame `k` is
/// identical across Linux, Atrium Vulkan, and Atrium Native runs.
pub fn animate_scene(
    metrics: Res<BenchMetrics>,
    mut statues: Query<(&AnimatedStatue, &mut Transform), Without<OrbitingLight>>,
    mut lights: Query<(&OrbitingLight, &mut Transform), Without<AnimatedStatue>>,
) {
    let t = (metrics.total_frames as f32) / 60.0;
    for (s, mut tf) in &mut statues {
        tf.translation = s.base_pos + Vec3::new(0.0, s.bob_amp * (t * 2.0 + s.phase).sin(), 0.0);
        tf.rotation = Quat::from_euler(
            EulerRot::YXZ,
            s.phase + t * s.spin_speed,
            0.25 * (t + s.phase).cos(),
            0.0,
        );
    }
    for (l, mut tf) in &mut lights {
        let a = l.phase + t * l.angular_speed;
        tf.translation = Vec3::new(
            l.radius * a.cos(),
            l.height + 0.35 * (t * 1.7 + l.phase).sin(),
            l.radius * a.sin(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Preset;

    #[test]
    fn procedural_textures_have_valid_dimensions_and_cutout_alpha() {
        let albedo = make_procedural_albedo_image(3);
        assert_eq!(albedo.width(), 64);
        assert_eq!(albedo.height(), 64);

        let foliage = make_cutout_foliage_image();
        let bytes = foliage.data.as_ref().expect("image bytes");
        let opaque_px = bytes.chunks_exact(4).filter(|px| px[3] == 255).count();
        let transparent_px = bytes.chunks_exact(4).filter(|px| px[3] == 0).count();
        assert!(opaque_px > 500 && transparent_px > 500, "foliage mask must have both leaf and cutout pixels");
    }

    #[test]
    fn material_palette_matches_preset_count() {
        for preset in [Preset::Low, Preset::Med, Preset::High, Preset::Extreme] {
            let p = build_material_palette(preset.material_count());
            assert_eq!(p.len(), preset.material_count());
        }
    }
}
