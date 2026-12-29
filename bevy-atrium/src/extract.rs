//! Retained Bevy `3d_api` → `fresco-3d::Snapshot` scene extraction and caching.
//!
//! Meshes (`Assets<Mesh>`) and textures (`Assets<Image>`) are converted once
//! into content-hashed `Arc<fresco_3d::Geometry>` / `Arc<fresco_3d::Texture>`
//! handles and cached by Bevy `AssetId` so GPU buffers and textures upload once
//! and stay resident across frames.

use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;
use std::sync::Arc;

use bevy::asset::AssetEvent;
use bevy::ecs::message::{MessageCursor, Messages};
use bevy::math::Affine3A;
use bevy::mesh::{Indices, Mesh, PrimitiveTopology, VertexAttributeValues};
use bevy::prelude::*;
use fresco_3d::{
    Geometry, GeometryParams, GeometrySurface, LightParams, PhysicalCameraParams,
    PhysicalEnvironmentParams, PhysicalSurfaceParams, Snapshot, SunParams, Texture, HAS_NORMALS,
    HAS_UVS, MAX_GEOMETRY_TRIANGLES, MAX_LIGHTS, MAX_LIGHT_POWER, MAX_LIGHT_RANGE, MAX_NORMAL,
    MAX_SHADOWED, MAX_SHADOW_CONE, MAX_TEXTURE_SIDE,
};
use sha2::{Digest, Sha256};
use wgpu_types::TextureFormat;

use crate::material::AtriumMaterial;

/// Maximum cached meshes held by [`RetainedAssetCache`].
///
/// Each cached mesh allocates at most 2 AGNP buffers (VBO + IBO), so `1536`
/// meshes use at most `3072` of AGNP's `4096` `MAX_BUFFERS`, leaving ample
/// headroom for finish/light/row/staging buffers.
pub const MAX_CACHED_MESHES: usize = 1_536;
/// Maximum cached textures held by [`RetainedAssetCache`].
pub const MAX_CACHED_TEXTURES: usize = 1024;
/// Maximum vertices accepted in a single Bevy mesh conversion.
pub const MAX_MESH_VERTICES: usize = 1 << 20;
/// Maximum scene placements extracted per frame.
///
/// With `depth_prepass = true`, each opaque/cutout placement emits 2 draws;
/// `8_192` keeps total draws within AGNP's `MAX_DRAWS` (`16_384`).
pub const MAX_FRAME_PLACEMENTS: usize = 8_192;
/// Maximum cumulative triangles across all placements in a single extracted frame.
pub const MAX_FRAME_TRIANGLES: u32 = MAX_GEOMETRY_TRIANGLES;

/// Diagnostics emitted per extracted [`Snapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractStats {
    pub placements: usize,
    pub skipped_invalid: usize,
    pub lights: usize,
    pub shadowed_spots: usize,
    pub cached_meshes: usize,
    pub cached_textures: usize,
}

/// Persistent cache mapping Bevy asset IDs to retained `Arc<Geometry>` and
/// `Arc<Texture>` handles so `ludus-render` recognizes unchanged assets across frames.
#[derive(Resource, Default)]
pub struct RetainedAssetCache {
    meshes: HashMap<AssetId<Mesh>, Arc<Geometry>>,
    textures: HashMap<AssetId<Image>, Arc<Texture>>,
    mesh_events: MessageCursor<AssetEvent<Mesh>>,
    image_events: MessageCursor<AssetEvent<Image>>,
}

impl RetainedAssetCache {
    /// Look up or convert a Bevy `Mesh` into a retained [`fresco_3d::Geometry`].
    pub fn get_or_convert_mesh(
        &mut self,
        id: AssetId<Mesh>,
        meshes: &Assets<Mesh>,
    ) -> Option<Arc<Geometry>> {
        if let Some(cached) = self.meshes.get(&id) {
            return Some(Arc::clone(cached));
        }
        if self.meshes.len() >= MAX_CACHED_MESHES {
            return None;
        }
        let mesh = meshes.get(id)?;
        let geom = Arc::new(mesh_to_geometry(mesh)?);
        self.meshes.insert(id, Arc::clone(&geom));
        Some(geom)
    }

    /// Look up or convert a Bevy `Image` into a retained [`fresco_3d::Texture`].
    pub fn get_or_convert_texture(
        &mut self,
        id: AssetId<Image>,
        images: &Assets<Image>,
    ) -> Option<Arc<Texture>> {
        if let Some(cached) = self.textures.get(&id) {
            return Some(Arc::clone(cached));
        }
        if self.textures.len() >= MAX_CACHED_TEXTURES {
            return None;
        }
        let img = images.get(id)?;
        let tex = Arc::new(texture_from_image(img)?);
        self.textures.insert(id, Arc::clone(&tex));
        Some(tex)
    }

    /// Explicitly invalidate a cached mesh (e.g. after out-of-band mutation).
    pub fn invalidate_mesh(&mut self, id: AssetId<Mesh>) {
        self.meshes.remove(&id);
    }

    /// Explicitly invalidate a cached texture (e.g. after out-of-band mutation).
    pub fn invalidate_texture(&mut self, id: AssetId<Image>) {
        self.textures.remove(&id);
    }

    /// Drain Bevy [`AssetEvent`] streams to drop modified or removed entries so
    /// in-place mutations via `Assets::get_mut` are re-converted on the next frame.
    pub fn apply_events(
        &mut self,
        mesh_events: Option<&Messages<AssetEvent<Mesh>>>,
        image_events: Option<&Messages<AssetEvent<Image>>>,
    ) {
        if let Some(events) = mesh_events {
            for ev in self.mesh_events.read(events) {
                match ev {
                    AssetEvent::Modified { id }
                    | AssetEvent::Removed { id }
                    | AssetEvent::Unused { id } => {
                        self.meshes.remove(id);
                    }
                    _ => {}
                }
            }
        }
        if let Some(events) = image_events {
            for ev in self.image_events.read(events) {
                match ev {
                    AssetEvent::Modified { id }
                    | AssetEvent::Removed { id }
                    | AssetEvent::Unused { id } => {
                        self.textures.remove(id);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Drop cached entries whose Bevy assets were removed.
    pub fn prune(&mut self, meshes: &Assets<Mesh>, images: Option<&Assets<Image>>) {
        self.meshes.retain(|id, _| meshes.contains(*id));
        if let Some(images) = images {
            self.textures.retain(|id, _| images.contains(*id));
        } else {
            self.textures.clear();
        }
    }

    pub fn mesh_count(&self) -> usize {
        self.meshes.len()
    }

    pub fn texture_count(&self) -> usize {
        self.textures.len()
    }
}

fn normalize_finite(v: Vec3) -> Option<Vec3> {
    if !v.is_finite() {
        return None;
    }
    let len = v.length();
    if !len.is_finite() || len < 1e-6 {
        return None;
    }
    let unit = v / len;
    unit.is_finite().then_some(unit)
}

/// Convert a Bevy [`Affine3A`] + vertical FOV (radians) + viewport dimensions
/// into a validated [`fresco_3d::PhysicalCameraParams`].
///
/// Extracts origin and orthonormalized axes directly from `affine.matrix3`
/// without calling `GlobalTransform::compute_transform()`, failing closed (`None`)
/// on non-finite, out-of-range (`> 1e6`), or degenerate camera frames.
pub fn camera_from_affine(
    affine: &Affine3A,
    fov_y_radians: f32,
    width: u32,
    height: u32,
) -> Option<PhysicalCameraParams> {
    let origin = Vec3::from(affine.translation);
    if !origin.is_finite()
        || origin.x.abs() > 1e6
        || origin.y.abs() > 1e6
        || origin.z.abs() > 1e6
    {
        return None;
    }
    // Bevy camera looks along local -Z, with +X right and +Y up.
    let forward = normalize_finite(-Vec3::from(affine.matrix3.z_axis))?;
    let right_raw = Vec3::from(affine.matrix3.x_axis);
    if !right_raw.is_finite() {
        return None;
    }
    let right = normalize_finite(right_raw - forward * right_raw.dot(forward))?;
    let up_raw = Vec3::from(affine.matrix3.y_axis);
    if !up_raw.is_finite() {
        return None;
    }
    let up = normalize_finite(
        up_raw - forward * up_raw.dot(forward) - right * up_raw.dot(right),
    )?;

    let fov = if fov_y_radians.is_finite() {
        fov_y_radians.clamp(0.1, 2.8)
    } else {
        std::f32::consts::FRAC_PI_4
    };
    let aspect = (width.max(1) as f32) / (height.max(1) as f32);
    let half_h = (fov * 0.5).tan();
    let half_w = half_h * aspect;

    let horizontal = right * (2.0 * half_w);
    let vertical = up * (2.0 * half_h);
    let lower_left = origin + forward - right * half_w - up * half_h;
    if !horizontal.is_finite() || !vertical.is_finite() || !lower_left.is_finite() {
        return None;
    }

    Some(PhysicalCameraParams {
        origin: origin.to_array(),
        lower_left: lower_left.to_array(),
        horizontal: horizontal.to_array(),
        vertical: vertical.to_array(),
    })
}

/// Convert a Bevy `Transform` + vertical FOV (radians) + viewport dimensions
/// into a validated [`fresco_3d::PhysicalCameraParams`].
///
/// Bevy uses right-handed Y-up coordinates where a camera looks along `-Z`
/// (`tf.forward()`), with `+X` right (`tf.right()`) and `+Y` up (`tf.up()`).
/// `fresco-3d` defines an image plane spanned by `lower_left + u * horizontal + v * vertical`
/// (`u` right, `v` up from bottom-left).
pub fn camera_from_transform(
    tf: &Transform,
    fov_y_radians: f32,
    width: u32,
    height: u32,
) -> Option<PhysicalCameraParams> {
    camera_from_affine(&tf.compute_affine(), fov_y_radians, width, height)
}

/// Convert a Bevy [`Affine3A`] directly into a validated row-major 3×4 affine matrix
/// for [`fresco_3d::GeometrySurface::world_from_mesh`].
///
/// Preserves arbitrary shear from non-uniform parent scales and never invokes
/// `GlobalTransform::compute_transform()`. Fails closed (`None`) on non-finite,
/// out-of-range (`> 1e6`), or singular (`|det| < 1e-12`) transforms.
pub fn affine_to_rows(affine: &Affine3A) -> Option<[[f32; 4]; 3]> {
    let x = affine.matrix3.x_axis;
    let y = affine.matrix3.y_axis;
    let z = affine.matrix3.z_axis;
    let t = affine.translation;
    let rows = [
        [x.x, y.x, z.x, t.x],
        [x.y, y.y, z.y, t.y],
        [x.z, y.z, z.z, t.z],
    ];
    if !rows
        .iter()
        .flatten()
        .all(|v| v.is_finite() && v.abs() <= 1e6)
    {
        return None;
    }
    let [a, b, c] = rows.map(|r| r.map(f64::from));
    let det = a[0] * (b[1] * c[2] - b[2] * c[1])
        + a[1] * (b[2] * c[0] - b[0] * c[2])
        + a[2] * (b[0] * c[1] - b[1] * c[0]);
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    Some(rows)
}

/// Convert a Bevy [`Transform`] into a validated row-major 3×4 affine matrix
/// for [`fresco_3d::GeometrySurface::world_from_mesh`].
///
/// Fails closed (`None`) on non-finite, out-of-range (`> 1e6`), or singular
/// (`|det| < 1e-12`) transforms so invalid entities never poison the renderer.
pub fn transform_to_rows(tf: &Transform) -> Option<[[f32; 4]; 3]> {
    affine_to_rows(&tf.compute_affine())
}

/// Convert a Bevy [`Mesh`] (`TriangleList`) into a validated retained
/// [`fresco_3d::Geometry`] with finite positions, unit normals, and UVs.
pub fn mesh_to_geometry(mesh: &Mesh) -> Option<Geometry> {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return None;
    }

    let raw_positions = match mesh.attribute(Mesh::ATTRIBUTE_POSITION)? {
        VertexAttributeValues::Float32x3(v) => v,
        _ => return None,
    };
    if raw_positions.is_empty() || raw_positions.len() > MAX_MESH_VERTICES {
        return None;
    }
    for p in raw_positions {
        if !p.iter().all(|c| c.is_finite() && c.abs() <= 1e6) {
            return None;
        }
    }
    let positions = raw_positions.clone();
    let vert_count = positions.len();

    let mut triangles: Vec<[u32; 3]> = match mesh.indices() {
        Some(Indices::U16(idx)) => {
            let tri_count = idx.len() / 3;
            if tri_count == 0 || tri_count > MAX_GEOMETRY_TRIANGLES as usize {
                return None;
            }
            let mut out = Vec::with_capacity(tri_count);
            for tri in idx.chunks_exact(3) {
                let (a, b, c) = (u32::from(tri[0]), u32::from(tri[1]), u32::from(tri[2]));
                if (a as usize) >= vert_count
                    || (b as usize) >= vert_count
                    || (c as usize) >= vert_count
                {
                    return None;
                }
                out.push([a, b, c]);
            }
            out
        }
        Some(Indices::U32(idx)) => {
            let tri_count = idx.len() / 3;
            if tri_count == 0 || tri_count > MAX_GEOMETRY_TRIANGLES as usize {
                return None;
            }
            let mut out = Vec::with_capacity(tri_count);
            for tri in idx.chunks_exact(3) {
                let (a, b, c) = (tri[0], tri[1], tri[2]);
                if (a as usize) >= vert_count
                    || (b as usize) >= vert_count
                    || (c as usize) >= vert_count
                {
                    return None;
                }
                out.push([a, b, c]);
            }
            out
        }
        None => {
            let tri_count = vert_count / 3;
            if tri_count == 0 || tri_count > MAX_GEOMETRY_TRIANGLES as usize {
                return None;
            }
            let mut out = Vec::with_capacity(tri_count);
            for i in 0..tri_count {
                let base = (i * 3) as u32;
                out.push([base, base + 1, base + 2]);
            }
            out
        }
    };

    // Drop degenerate zero-index-reuse triangles gracefully only if needed; keep valid list.
    triangles.retain(|&[a, b, c]| a != b && b != c && a != c);
    if triangles.is_empty() {
        return None;
    }

    let normals: Vec<[f32; 3]> = match mesh.attribute(Mesh::ATTRIBUTE_NORMAL) {
        Some(VertexAttributeValues::Float32x3(ns)) if ns.len() == vert_count => ns
            .iter()
            .map(|n| {
                let v = Vec3::from_array(*n);
                let len = v.length();
                if v.is_finite() && len.is_finite() && len > 1e-6 && len <= MAX_NORMAL {
                    let u = v / len;
                    if u.is_finite() {
                        u.to_array()
                    } else {
                        [0.0, 1.0, 0.0]
                    }
                } else {
                    [0.0, 1.0, 0.0]
                }
            })
            .collect(),
        _ => {
            // Accumulate smooth vertex normals in f64 to avoid f32 cross-product overflow.
            let mut accum = vec![[0.0f64; 3]; vert_count];
            for &[ia, ib, ic] in &triangles {
                let a = positions[ia as usize].map(f64::from);
                let b = positions[ib as usize].map(f64::from);
                let c = positions[ic as usize].map(f64::from);
                let ab = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                let ac = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                let nx = ab[1] * ac[2] - ab[2] * ac[1];
                let ny = ab[2] * ac[0] - ab[0] * ac[2];
                let nz = ab[0] * ac[1] - ab[1] * ac[0];
                if nx.is_finite() && ny.is_finite() && nz.is_finite() {
                    for idx in [ia as usize, ib as usize, ic as usize] {
                        accum[idx][0] += nx;
                        accum[idx][1] += ny;
                        accum[idx][2] += nz;
                    }
                }
            }
            accum
                .into_iter()
                .map(|[x, y, z]| {
                    let len = (x * x + y * y + z * z).sqrt();
                    if x.is_finite() && y.is_finite() && z.is_finite() && len.is_finite() && len > 1e-6 {
                        let out = [(x / len) as f32, (y / len) as f32, (z / len) as f32];
                        if out.iter().all(|c| c.is_finite()) {
                            return out;
                        }
                    }
                    [0.0, 1.0, 0.0]
                })
                .collect()
        }
    };

    let uvs: Vec<[f32; 2]> = match mesh.attribute(Mesh::ATTRIBUTE_UV_0) {
        Some(VertexAttributeValues::Float32x2(uv)) if uv.len() == vert_count => uv
            .iter()
            .map(|u| {
                if u[0].is_finite() && u[1].is_finite() {
                    *u
                } else {
                    [0.0, 0.0]
                }
            })
            .collect(),
        _ => vec![[0.0, 0.0]; vert_count],
    };

    // Content-addressed digest over canonical mesh payload.
    let mut hasher = Sha256::new();
    hasher.update((positions.len() as u32).to_le_bytes());
    hasher.update((triangles.len() as u32).to_le_bytes());
    for p in &positions {
        for c in p {
            hasher.update(c.to_le_bytes());
        }
    }
    for t in &triangles {
        for i in t {
            hasher.update(i.to_le_bytes());
        }
    }
    for n in &normals {
        for c in n {
            hasher.update(c.to_le_bytes());
        }
    }
    for u in &uvs {
        for c in u {
            hasher.update(c.to_le_bytes());
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();

    Some(Geometry {
        declared: GeometryParams {
            vertices: u32::try_from(positions.len()).ok()?,
            triangles: u32::try_from(triangles.len()).ok()?,
            streams: HAS_NORMALS | HAS_UVS,
        },
        asset: Some(digest),
        positions,
        triangles,
        normals,
        uvs,
        skin: Vec::new(),
        joints: 0,
    })
}

/// Convert a Bevy RGBA8 [`Image`] into a content-addressed retained [`fresco_3d::Texture`].
pub fn texture_from_image(image: &Image) -> Option<Texture> {
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 || width > MAX_TEXTURE_SIDE || height > MAX_TEXTURE_SIDE {
        return None;
    }
    let raw = image.data.as_ref()?;
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if raw.len() < expected {
        return None;
    }
    let rgba = match image.texture_descriptor.format {
        TextureFormat::Rgba8UnormSrgb | TextureFormat::Rgba8Unorm => raw[..expected].to_vec(),
        TextureFormat::Bgra8UnormSrgb | TextureFormat::Bgra8Unorm => {
            let mut out = Vec::with_capacity(expected);
            for px in raw[..expected].chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            out
        }
        _ => return None,
    };

    let mut hasher = Sha256::new();
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    hasher.update(&rgba);
    let asset: [u8; 32] = hasher.finalize().into();

    Some(Texture {
        width,
        height,
        rgba,
        asset,
    })
}

fn clamp_radiance(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1e6)
    } else {
        0.0
    }
}

fn clamp_light_power(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, MAX_LIGHT_POWER)
    } else {
        0.0
    }
}

fn color_linear_rgb(color: Color) -> [f32; 3] {
    let lin = color.to_linear();
    [
        clamp_radiance(lin.red),
        clamp_radiance(lin.green),
        clamp_radiance(lin.blue),
    ]
}

fn resolved_affine(gtf: Option<&GlobalTransform>, tf: &Transform) -> Affine3A {
    gtf.map(|g| g.affine()).unwrap_or_else(|| tf.compute_affine())
}

/// Extract a complete retained [`fresco_3d::Snapshot`] from a Bevy [`World`]
/// using [`RetainedAssetCache`] for zero-reupload geometry and texture sharing.
pub fn extract_snapshot(
    world: &mut World,
    width: u32,
    height: u32,
) -> Option<(Snapshot, ExtractStats)> {
    // 1. Find primary valid Camera3d affine transform + FOV.
    let mut cam_query = world.query_filtered::<(
        Option<&GlobalTransform>,
        &Transform,
        Option<&Projection>,
    ), With<Camera3d>>();
    let camera = {
        let mut found = None;
        for (gtf, tf, proj) in cam_query.iter(world) {
            let affine = resolved_affine(gtf, tf);
            let fov = match proj {
                Some(Projection::Perspective(p)) => p.fov,
                _ => std::f32::consts::FRAC_PI_4,
            };
            if let Some(cam) = camera_from_affine(&affine, fov, width, height) {
                found = Some(cam);
                break;
            }
        }
        found?
    };

    // 2. Ambient environment radiance (clamped to finite 0..=1e6).
    let environment = if let Some(amb) = world.get_resource::<GlobalAmbientLight>() {
        let rgb = color_linear_rgb(amb.color);
        let scale = if amb.brightness.is_finite() {
            (amb.brightness / 600.0).clamp(0.0, 100.0)
        } else {
            0.35
        };
        PhysicalEnvironmentParams {
            radiance: [
                clamp_radiance(rgb[0] * scale),
                clamp_radiance(rgb[1] * scale),
                clamp_radiance(rgb[2] * scale),
            ],
        }
    } else {
        PhysicalEnvironmentParams {
            radiance: [0.25, 0.28, 0.34],
        }
    };

    // 3. Directional sun light (at most one in `fresco-3d`).
    let mut sun_query = world.query::<(Option<&GlobalTransform>, &Transform, &DirectionalLight)>();
    let sun = sun_query.iter(world).next().and_then(|(gtf, tf, dir)| {
        let affine = resolved_affine(gtf, tf);
        // Bevy DirectionalLight shines along local -Z, so local +Z points TOWARDS the sun.
        let towards_sun = Vec3::from(affine.matrix3.z_axis);
        let len = towards_sun.length();
        if !towards_sun.is_finite() || !len.is_finite() || len < 1e-4 {
            return None;
        }
        let unit = towards_sun / len;
        if !unit.is_finite() {
            return None;
        }
        let rgb = color_linear_rgb(dir.color);
        let scale = if dir.illuminance.is_finite() {
            (dir.illuminance / 6_000.0).clamp(0.0, 1e4)
        } else {
            3.0
        };
        Some(SunParams {
            direction: unit.to_array(),
            irradiance: [
                clamp_radiance(rgb[0] * scale),
                clamp_radiance(rgb[1] * scale),
                clamp_radiance(rgb[2] * scale),
            ],
        })
    });

    // 4. Point and spot lights (capped at MAX_LIGHTS / MAX_SHADOWED).
    let mut lights = Vec::new();
    let mut shadowed_spots = 0usize;

    let mut point_query = world.query::<(Option<&GlobalTransform>, &Transform, &PointLight)>();
    for (gtf, tf, pl) in point_query.iter(world) {
        if lights.len() >= MAX_LIGHTS {
            break;
        }
        let affine = resolved_affine(gtf, tf);
        let pos = Vec3::from(affine.translation).to_array();
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= 1e6) {
            continue;
        }
        let range = if pl.range.is_finite() && pl.range > 0.0 {
            pl.range.min(MAX_LIGHT_RANGE)
        } else {
            continue;
        };
        let rgb = color_linear_rgb(pl.color);
        // Lumens -> radiant watts per channel (approximate luminous efficacy 683 lm/W).
        let watts = if pl.intensity.is_finite() && pl.intensity >= 0.0 {
            (pl.intensity / 683.0).min(MAX_LIGHT_POWER)
        } else {
            0.0
        };
        let lp = LightParams {
            position: pos,
            power: [
                clamp_light_power(rgb[0] * watts),
                clamp_light_power(rgb[1] * watts),
                clamp_light_power(rgb[2] * watts),
            ],
            range,
            spot: 0,
            direction: [0.0; 3],
            cone: [0.0; 2],
            shadow: 0,
        };
        if lp.valid() {
            lights.push(lp);
        }
    }

    let mut spot_query = world.query::<(Option<&GlobalTransform>, &Transform, &SpotLight)>();
    for (gtf, tf, sl) in spot_query.iter(world) {
        if lights.len() >= MAX_LIGHTS {
            break;
        }
        let affine = resolved_affine(gtf, tf);
        let pos = Vec3::from(affine.translation).to_array();
        if !pos.iter().all(|v| v.is_finite() && v.abs() <= 1e6) {
            continue;
        }
        let fwd = -Vec3::from(affine.matrix3.z_axis);
        let len = fwd.length();
        if !fwd.is_finite() || !len.is_finite() || len < 1e-4 {
            continue;
        }
        let unit = fwd / len;
        if !unit.is_finite() {
            continue;
        }
        let dir = unit.to_array();
        let range = if sl.range.is_finite() && sl.range > 0.0 {
            sl.range.min(MAX_LIGHT_RANGE)
        } else {
            continue;
        };
        let outer = if sl.outer_angle.is_finite() {
            sl.outer_angle.clamp(0.02, FRAC_PI_2)
        } else {
            0.7
        };
        let inner = if sl.inner_angle.is_finite() {
            sl.inner_angle.clamp(0.0, outer)
        } else {
            0.0
        };
        let cast_shadow =
            sl.shadow_maps_enabled && shadowed_spots < MAX_SHADOWED && outer <= MAX_SHADOW_CONE;
        let rgb = color_linear_rgb(sl.color);
        let watts = if sl.intensity.is_finite() && sl.intensity >= 0.0 {
            (sl.intensity / 683.0).min(MAX_LIGHT_POWER)
        } else {
            0.0
        };
        let lp = LightParams {
            position: pos,
            power: [
                clamp_light_power(rgb[0] * watts),
                clamp_light_power(rgb[1] * watts),
                clamp_light_power(rgb[2] * watts),
            ],
            range,
            spot: 1,
            direction: dir,
            cone: [inner, outer],
            shadow: if cast_shadow { 1 } else { 0 },
        };
        if lp.valid() {
            if cast_shadow {
                shadowed_spots += 1;
            }
            lights.push(lp);
        }
    }

    // 5. Collect visible mesh placements and convert/cache geometry & textures.
    struct PendingPlacement {
        mesh_id: AssetId<Mesh>,
        rows: [[f32; 4]; 3],
        material: AtriumMaterial,
    }

    let mut skipped_invalid = 0usize;
    let mut pending = Vec::new();
    let mut mesh_query = world.query::<(
        &Mesh3d,
        Option<&GlobalTransform>,
        &Transform,
        Option<&AtriumMaterial>,
        Option<&InheritedVisibility>,
        Option<&Visibility>,
    )>();
    for (mesh_handle, gtf, tf, mat, inherited_vis, vis) in mesh_query.iter(world) {
        if matches!(vis, Some(Visibility::Hidden)) {
            continue;
        }
        if let Some(iv) = inherited_vis {
            if !iv.get() {
                continue;
            }
        }
        if pending.len() >= MAX_FRAME_PLACEMENTS {
            skipped_invalid += 1;
            continue;
        }
        let affine = resolved_affine(gtf, tf);
        let Some(rows) = affine_to_rows(&affine) else {
            skipped_invalid += 1;
            continue;
        };
        pending.push(PendingPlacement {
            mesh_id: mesh_handle.0.id(),
            rows,
            material: mat.cloned().unwrap_or_default(),
        });
    }

    // Pull cache out temporarily so we can borrow Assets<Mesh>, Assets<Image>, and AssetEvent messages.
    let mut cache = world
        .remove_resource::<RetainedAssetCache>()
        .unwrap_or_default();
    let mut geometry = Vec::with_capacity(pending.len());
    let mut total_triangles: u32 = 0;
    {
        let mesh_events = world.get_resource::<Messages<AssetEvent<Mesh>>>();
        let image_events = world.get_resource::<Messages<AssetEvent<Image>>>();
        cache.apply_events(mesh_events, image_events);

        let meshes = world.get_resource::<Assets<Mesh>>();
        let images = world.get_resource::<Assets<Image>>();
        if let Some(meshes) = meshes {
            cache.prune(meshes, images);
            for item in pending {
                let Some(geom) = cache.get_or_convert_mesh(item.mesh_id, meshes) else {
                    skipped_invalid += 1;
                    continue;
                };
                match total_triangles.checked_add(geom.declared.triangles) {
                    Some(next) if next <= MAX_FRAME_TRIANGLES => total_triangles = next,
                    _ => {
                        skipped_invalid += 1;
                        continue;
                    }
                }
                let resolve_tex = |cache: &mut RetainedAssetCache,
                                   h: &Option<Handle<Image>>|
                 -> Option<Arc<Texture>> {
                    let images = images?;
                    h.as_ref()
                        .and_then(|handle| cache.get_or_convert_texture(handle.id(), images))
                };
                let base_tex = resolve_tex(&mut cache, &item.material.base_color_texture);
                let mr_tex = resolve_tex(&mut cache, &item.material.metallic_roughness_texture);
                let norm_tex = resolve_tex(&mut cache, &item.material.normal_map_texture);
                let occ_tex = resolve_tex(&mut cache, &item.material.occlusion_texture);
                let em_tex = resolve_tex(&mut cache, &item.material.emissive_texture);
                let finish = item
                    .material
                    .to_fresco_finish(mr_tex, norm_tex, occ_tex, em_tex);

                geometry.push(GeometrySurface {
                    geometry: geom,
                    surface: PhysicalSurfaceParams {
                        mesh: 0,
                        reflectance: item.material.reflectance(),
                    },
                    world_from_mesh: Some(item.rows),
                    texture: base_tex,
                    batch: None,
                    pose: None,
                    stage: None,
                    finish: Some(finish),
                });
            }
        }
    }
    let cached_meshes = cache.mesh_count();
    let cached_textures = cache.texture_count();
    world.insert_resource(cache);

    let stats = ExtractStats {
        placements: geometry.len(),
        skipped_invalid,
        lights: lights.len(),
        shadowed_spots,
        cached_meshes,
        cached_textures,
    };

    let snapshot = Snapshot {
        surfaces: Vec::new(),
        geometry,
        camera,
        environment,
        sun,
        emitters: Vec::new(),
        lights,
    };
    Some((snapshot, stats))
}
