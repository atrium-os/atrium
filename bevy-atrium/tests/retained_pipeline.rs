//! Unit and live native-executor E2E tests for `bevy-atrium`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use atrium_gpu_native_proto::ShaderTarget;
use bevy::asset::RenderAssetUsages;
use bevy::math::{Affine3A, Mat3};
use bevy::mesh::{Indices, Mesh, PrimitiveTopology};
use bevy::prelude::*;
use bevy_atrium::{
    affine_to_rows, camera_from_affine, camera_from_transform, capture_last_frame,
    extract_snapshot, mesh_to_geometry, refresh_timing_stats, texture_from_image,
    transform_to_rows, write_rgba8_ppm, AtriumAlpha, AtriumFrameStats, AtriumMaterial,
    AtriumNativeConfig, AtriumNativePlugin, AtriumRenderSet, AtriumTransport, QualityBias,
    RetainedAssetCache, TargetBudget, ThermalTier,
};
use wgpu_types::{Extent3d, TextureDimension, TextureFormat};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..64 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = std::env::temp_dir().join(format!("{prefix}-{pid}-{n}"));
            if std::fs::create_dir(&candidate).is_ok() {
                return Self { path: candidate };
            }
        }
        panic!("failed to create unique temp dir for {prefix}");
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct NativeToolchain {
    executor_bin: PathBuf,
    compiler_bin: PathBuf,
    aot_path: PathBuf,
    shaders_dir: PathBuf,
    _aot_dir: TempDir,
}

fn find_newest_crate_bin(crate_dir: &str, bin_name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let crate_path = root.join(crate_dir);
    let newest = ["release", "debug"]
        .into_iter()
        .map(|profile| crate_path.join("target").join(profile).join(bin_name))
        .filter(|p| p.is_file())
        .max_by_key(|p| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        });
    if let Some(p) = newest {
        return p;
    }
    let status = Command::new("cargo")
        .args(["build", "--locked"])
        .current_dir(&crate_path)
        .status()
        .expect("cargo build crate bin");
    assert!(status.success(), "cargo build failed in {}", crate_path.display());
    crate_path.join("target").join("debug").join(bin_name)
}

fn build_toolchain() -> NativeToolchain {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let shaders_dir = root.join("ludus-render").join("shaders");
    let executor_bin = std::env::var_os("LUDUS_NATIVE_GPU_EXEC")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            find_newest_crate_bin("atrium-gpu-native-executor", "atrium-gpu-native-executor")
        });
    let compiler_bin = std::env::var_os("ATRIUM_SHADER_COMPILE_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            find_newest_crate_bin("atrium-shader-compile", "atrium-shader-compile")
        });

    let aot_dir = TempDir::new("bevy-atrium-aot");
    let aot_path = aot_dir.path().join("ludus-gfx1036.aota");
    let out = Command::new(&compiler_bin)
        .args(["--aot-ludus", "--shaders"])
        .arg(&shaders_dir)
        .arg("--out")
        .arg(&aot_path)
        .args(["--target", "gfx1036"])
        .output()
        .expect("invoke atrium-shader-compile --aot-ludus");
    assert!(
        out.status.success(),
        "atrium-shader-compile failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    NativeToolchain {
        executor_bin,
        compiler_bin,
        aot_path,
        shaders_dir,
        _aot_dir: aot_dir,
    }
}

fn make_rgba_image(w: u32, h: u32, format: TextureFormat, fill: [u8; 4]) -> Image {
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let checker = ((x / 4) + (y / 4)) % 2 == 0;
            let mut px = fill;
            if !checker {
                px[0] = px[0].saturating_sub(40);
                px[1] = px[1].saturating_sub(30);
            }
            data.extend_from_slice(&px);
        }
    }
    Image::new(
        Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        data,
        format,
        RenderAssetUsages::MAIN_WORLD,
    )
}

#[test]
fn camera_and_transform_translation_match_fresco_invariants() {
    let tf = Transform::from_xyz(0.0, 2.0, 5.0).looking_at(Vec3::new(0.0, 2.0, 0.0), Vec3::Y);
    let cam = camera_from_transform(&tf, std::f32::consts::FRAC_PI_2, 160, 80)
        .expect("valid camera transform");
    assert_eq!(cam.origin, [0.0, 2.0, 5.0]);
    // With 90 deg vertical FOV and aspect 2.0 at distance 1.0: half_h = 1.0, half_w = 2.0.
    assert!((cam.horizontal[0] - 4.0).abs() < 1e-4);
    assert!((cam.vertical[1] - 2.0).abs() < 1e-4);
    assert!((cam.lower_left[0] - (-2.0)).abs() < 1e-4);
    assert!((cam.lower_left[1] - 1.0).abs() < 1e-4);
    assert!((cam.lower_left[2] - 4.0).abs() < 1e-4);

    // Degenerate / non-finite cameras fail closed instead of panicking or emitting NaN.
    assert!(camera_from_affine(&Affine3A::ZERO, 1.0, 64, 48).is_none());
    let nan_cam = Transform::from_xyz(f32::NAN, 0.0, 0.0);
    assert!(camera_from_transform(&nan_cam, 1.0, 64, 48).is_none());

    // Valid transform succeeds; singular / NaN / out-of-range transforms fail closed.
    assert!(transform_to_rows(&Transform::from_xyz(1.0, 2.0, 3.0)).is_some());
    assert!(transform_to_rows(&Transform::from_scale(Vec3::ZERO)).is_none());
    assert!(transform_to_rows(&Transform::from_xyz(f32::NAN, 0.0, 0.0)).is_none());
    assert!(transform_to_rows(&Transform::from_xyz(2e6, 0.0, 0.0)).is_none());

    // Direct Affine3A extraction preserves shear (off-diagonal elements) without decomposing.
    let sheared = Affine3A::from_mat3_translation(
        Mat3::from_cols(
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.5, 1.0, 0.0),
            Vec3::new(0.0, 0.0, 1.0),
        ),
        Vec3::new(2.0, 3.0, 4.0),
    );
    let rows = affine_to_rows(&sheared).expect("sheared affine");
    assert!((rows[0][1] - 0.5).abs() < 1e-6, "shear term must be preserved");
    assert!((rows[0][3] - 2.0).abs() < 1e-6);
    assert!(affine_to_rows(&Affine3A::ZERO).is_none());

    // sRGB -> linear material helper matches Bevy's sRGB curve (0.28 sRGB ~ 0.064 linear).
    let lin = AtriumMaterial::srgba_to_linear([0.28, 0.68, 0.92, 0.34]);
    assert!(lin[0] > 0.05 && lin[0] < 0.08, "expected linear ~0.064, got {}", lin[0]);
    assert!((lin[3] - 0.34).abs() < 1e-6);
}

#[test]
fn mesh_texture_conversion_and_retained_asset_cache_bounds() {
    // 1. Standard Bevy Cuboid converts cleanly with deterministic content hash.
    let cube = Mesh::from(Cuboid::new(1.0, 1.0, 1.0));
    let g1 = mesh_to_geometry(&cube).expect("cube geometry");
    let g2 = mesh_to_geometry(&cube).expect("cube geometry 2");
    assert_eq!(g1.asset, g2.asset);
    assert!(g1.declared.triangles >= 12);
    assert_eq!(g1.normals.len(), g1.positions.len());
    assert_eq!(g1.uvs.len(), g1.positions.len());

    // 2. Non-indexed triangle without normals computes unit face normals automatically.
    let mut bare = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::MAIN_WORLD);
    bare.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    let g_bare = mesh_to_geometry(&bare).expect("bare triangle");
    assert_eq!(g_bare.declared.triangles, 1);
    assert!((g_bare.normals[0][2] - 1.0).abs() < 1e-4);

    // 3. Invalid topology, NaN vertex, and out-of-range index fail closed.
    let mut lines = Mesh::new(PrimitiveTopology::LineList, RenderAssetUsages::MAIN_WORLD);
    lines.insert_attribute(Mesh::ATTRIBUTE_POSITION, vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]);
    assert!(mesh_to_geometry(&lines).is_none());

    let mut bad_idx = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::MAIN_WORLD);
    bad_idx.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    bad_idx.insert_indices(Indices::U16(vec![0, 1, 99]));
    assert!(mesh_to_geometry(&bad_idx).is_none());

    let mut nan_mesh = Mesh::new(PrimitiveTopology::TriangleList, RenderAssetUsages::MAIN_WORLD);
    nan_mesh.insert_attribute(
        Mesh::ATTRIBUTE_POSITION,
        vec![[f32::NAN, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    );
    assert!(mesh_to_geometry(&nan_mesh).is_none());

    // 4. BGRA8 swizzles to RGBA8; unsupported format fails closed.
    let bgra = make_rgba_image(8, 8, TextureFormat::Bgra8UnormSrgb, [10, 20, 200, 255]);
    let tex = texture_from_image(&bgra).expect("bgra texture");
    assert_eq!(&tex.rgba[0..4], &[200, 20, 10, 255]);

    let r8 = Image::new(
        Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        vec![0u8; 16],
        TextureFormat::R8Unorm,
        RenderAssetUsages::MAIN_WORLD,
    );
    assert!(texture_from_image(&r8).is_none());

    // 5. RetainedAssetCache shares identical Arc pointer across lookups and prunes cleanly.
    let mut meshes = Assets::<Mesh>::default();
    let mut images = Assets::<Image>::default();
    let mh = meshes.add(cube);
    let ih = images.add(make_rgba_image(8, 8, TextureFormat::Rgba8UnormSrgb, [200, 100, 50, 255]));
    let mut cache = RetainedAssetCache::default();
    let a1 = cache.get_or_convert_mesh(mh.id(), &meshes).expect("m1");
    let a2 = cache.get_or_convert_mesh(mh.id(), &meshes).expect("m2");
    assert!(Arc::ptr_eq(&a1, &a2), "mesh must be retained without re-conversion");
    let t1 = cache.get_or_convert_texture(ih.id(), &images).expect("t1");
    let t2 = cache.get_or_convert_texture(ih.id(), &images).expect("t2");
    assert!(Arc::ptr_eq(&t1, &t2), "texture must be retained without re-conversion");
    meshes.remove(&mh);
    images.remove(&ih);
    cache.prune(&meshes, Some(&images));
    assert_eq!(cache.mesh_count(), 0);
    assert_eq!(cache.texture_count(), 0);

    // 6. write_rgba8_ppm rejects zero dimensions and writes atomically without following symlinks.
    let tmp = TempDir::new("bevy-atrium-ppm-unit");
    assert!(write_rgba8_ppm(&tmp.path().join("zero.ppm"), 0, 16, &[]).is_err());
    assert!(write_rgba8_ppm(&tmp.path().join("zero2.ppm"), 16, 0, &[]).is_err());

    #[cfg(unix)]
    {
        let victim = tmp.path().join("victim.txt");
        std::fs::write(&victim, b"keep-me").expect("write victim");
        let link = tmp.path().join("out.ppm");
        std::os::unix::fs::symlink(&victim, &link).expect("create symlink");
        write_rgba8_ppm(&link, 1, 1, &[255, 0, 0, 255]).expect("atomic rename replaces symlink");
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"keep-me",
            "write_rgba8_ppm must replace symlink atomically without clobbering target"
        );
    }
}

#[test]
fn transform_propagation_visibility_untextured_and_asset_invalidation() {
    // Verify:
    // 1. Untextured app (NO ImagePlugin / Assets<Image>) extracts meshes cleanly.
    // 2. Visibility::Hidden entities are skipped; visible ones are extracted.
    // 3. HDR ambient / directional lights clamp finite radiance/irradiance <= 1e6.
    // 4. Assets<Mesh>::get_mut invalidates RetainedAssetCache via AssetEvent::Modified.
    // 5. AtriumNativePlugin configures TransformPlugin + AtriumRenderSet strictly AFTER
    //    TransformSystems::Propagate so a parent moved in Update propagates to its child's
    //    GlobalTransform on the SAME frame (no manual configure_sets here).
    let mut app = App::new();
    let probe_cfg = AtriumNativeConfig::new(64, 48, "/nonexistent-shaders-dir");
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        AtriumNativePlugin::new(probe_cfg),
    ));

    let cube_h = {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        meshes.add(Cuboid::new(1.0, 1.0, 1.0))
    };

    app.world_mut().insert_resource(GlobalAmbientLight {
        color: Color::LinearRgba(LinearRgba::rgb(1e9, 1e9, 1e9)),
        brightness: 1e9,
        ..default()
    });
    app.world_mut().spawn((
        DirectionalLight {
            color: Color::LinearRgba(LinearRgba::rgb(1e9, 2.0, 1.0)),
            illuminance: 1e9,
            ..default()
        },
        Transform::from_xyz(3.0, 4.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    app.world_mut().spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 1.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // Hidden mesh must be skipped.
    app.world_mut().spawn((
        Mesh3d(cube_h.clone()),
        Transform::from_xyz(0.0, 0.0, 0.0),
        Visibility::Hidden,
    ));

    // Parent + child hierarchy: parent is moved in Update; child's world X must
    // reflect parent.x + child.x in the SAME frame's PostUpdate AtriumRenderSet!
    #[derive(Component)]
    struct MovingParent;

    let parent = app
        .world_mut()
        .spawn((MovingParent, Transform::from_xyz(0.0, 0.0, 0.0)))
        .id();
    app.world_mut().spawn((
        Mesh3d(cube_h.clone()),
        Transform::from_xyz(1.5, 0.0, 0.0),
        ChildOf(parent),
    ));

    let observed_tx = Arc::new(Mutex::new(Vec::<f32>::new()));
    let observed_reader = Arc::clone(&observed_tx);

    app.add_systems(Update, move |mut q: Query<&mut Transform, With<MovingParent>>| {
        for mut tf in &mut q {
            tf.translation.x = 7.0;
        }
    });
    app.add_systems(
        PostUpdate,
        (move |world: &mut World| {
            let (snap, stats) = extract_snapshot(world, 64, 48).expect("extract snapshot");
            assert_eq!(stats.placements, 1, "only visible child mesh should be extracted");
            assert!(snap.environment.radiance.iter().all(|v| v.is_finite() && *v <= 1e6));
            let sun = snap.sun.expect("sun light");
            assert!(sun.irradiance.iter().all(|v| v.is_finite() && *v <= 1e6));
            let tx = snap.geometry[0].world_from_mesh.expect("world rows")[0][3];
            observed_reader.lock().unwrap().push(tx);
        })
        .in_set(AtriumRenderSet),
    );

    app.update();
    let txs = observed_tx.lock().unwrap().clone();
    assert_eq!(txs.len(), 1);
    assert!(
        (txs[0] - 8.5).abs() < 1e-4,
        "child world X must reflect parent(7.0) + child(1.5) = 8.5 in same frame, got {}",
        txs[0]
    );

    // Mutate mesh in-place and confirm RetainedAssetCache invalidates on AssetEvent::Modified.
    let before_digest = {
        let (snap, _) = extract_snapshot(app.world_mut(), 64, 48).expect("snap before");
        snap.geometry[0].geometry.asset
    };
    {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        if let Some(mut m) = meshes.get_mut(&cube_h) {
            *m = Mesh::from(Cuboid::new(3.0, 3.0, 3.0));
        }
    }
    // Tick once so Bevy's AssetEvent flush delivers AssetEvent::Modified, then extract.
    app.update();
    let after_digest = {
        let (snap, _) = extract_snapshot(app.world_mut(), 64, 48).expect("snap after");
        snap.geometry[0].geometry.asset
    };
    assert_ne!(
        before_digest, after_digest,
        "modifying a Mesh asset in-place must invalidate RetainedAssetCache"
    );
}

#[test]
fn live_bevy_scene_renders_through_native_executor_with_pbr_cutout_lights_and_drs() {
    let tc = build_toolchain();

    let mut cfg = AtriumNativeConfig::new(64, 48, &tc.shaders_dir);
    cfg.shadow_side = 64;
    cfg.transport = AtriumTransport::SpawnCpu {
        executor_bin: Some(tc.executor_bin.clone()),
        compiler_bin: Some(tc.compiler_bin.clone()),
        aot_path: Some(tc.aot_path.clone()),
        target: Some(ShaderTarget::Gfx1036),
        cache_dir: None,
    };
    // Enable Throttling Responsive budget to verify DRS scales down while producing full 64x48 output.
    cfg.target_budget_override = Some(TargetBudget {
        target_frame_us: 8_333,
        quality_bias: QualityBias::Responsive,
        thermal_tier: ThermalTier::Throttling,
    });

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        bevy::image::ImagePlugin::default(),
        AtriumNativePlugin::new(cfg),
    ));

    // Populate a rich Bevy 3D scene: opaque textured wall, metallic orb, cutout foliage,
    // translucent glass pane, directional sun, point light, shadow-casting spot light, and Camera3d.
    let (cube_h, sphere_h, wall_tex_h, leaf_tex_h) = {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        let c = meshes.add(Cuboid::new(2.0, 2.0, 0.25));
        let s = meshes.add(Sphere::new(0.6).mesh().uv(16, 12));
        drop(meshes);

        let mut images = app.world_mut().resource_mut::<Assets<Image>>();
        let wt = images.add(make_rgba_image(
            16,
            16,
            TextureFormat::Rgba8UnormSrgb,
            [210, 140, 90, 255],
        ));
        let mut leaf_data = vec![0u8; 16 * 16 * 4];
        for y in 0..16usize {
            for x in 0..16usize {
                let inside = (x as i32 - 8).pow(2) + (y as i32 - 8).pow(2) <= 36;
                let off = (y * 16 + x) * 4;
                leaf_data[off..off + 4].copy_from_slice(if inside {
                    &[50, 180, 60, 255]
                } else {
                    &[0, 0, 0, 0]
                });
            }
        }
        let lt = images.add(Image::new(
            Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            leaf_data,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::MAIN_WORLD,
        ));
        (c, s, wt, lt)
    };

    app.world_mut().insert_resource(GlobalAmbientLight {
        color: Color::srgb(0.6, 0.7, 0.9),
        brightness: 200.0,
        ..default()
    });
    app.world_mut().spawn((
        DirectionalLight {
            illuminance: 18_000.0,
            shadow_maps_enabled: true,
            ..default()
        },
        Transform::from_xyz(6.0, 10.0, 6.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    app.world_mut().spawn((
        PointLight {
            color: Color::srgb(1.0, 0.75, 0.4),
            intensity: 80_000.0,
            range: 12.0,
            ..default()
        },
        Transform::from_xyz(-2.0, 1.5, 2.5),
    ));
    app.world_mut().spawn((
        SpotLight {
            color: Color::srgb(0.9, 0.95, 1.0),
            intensity: 120_000.0,
            range: 16.0,
            inner_angle: 0.3,
            outer_angle: 0.7,
            shadow_maps_enabled: true,
            ..default()
        },
        Transform::from_xyz(2.5, 3.0, 3.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // 1. Opaque textured back wall.
    app.world_mut().spawn((
        Mesh3d(cube_h.clone()),
        Transform::from_xyz(0.0, 0.0, -1.2),
        AtriumMaterial {
            base_color: AtriumMaterial::srgba_to_linear([0.95, 0.85, 0.75, 1.0]),
            metallic: 0.1,
            roughness: 0.55,
            base_color_texture: Some(wall_tex_h),
            ..default()
        },
    ));
    // 2. Metallic PBR sphere.
    app.world_mut().spawn((
        Mesh3d(sphere_h),
        Transform::from_xyz(-0.55, 0.0, 0.0),
        AtriumMaterial::pbr(AtriumMaterial::srgba_to_linear([0.85, 0.3, 0.2, 1.0]), 0.85, 0.25),
    ));
    // 3. Alpha-cutout foliage panel.
    app.world_mut().spawn((
        Mesh3d(cube_h.clone()),
        Transform::from_xyz(0.65, 0.0, 0.2).with_scale(Vec3::splat(0.55)),
        AtriumMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            roughness: 0.7,
            alpha: AtriumAlpha::Cutout(0.5),
            base_color_texture: Some(leaf_tex_h),
            ..default()
        },
    ));
    // 4. Translucent glass pane.
    app.world_mut().spawn((
        Mesh3d(cube_h),
        Transform::from_xyz(0.0, 0.1, 0.8).with_scale(Vec3::new(0.45, 0.45, 0.1)),
        AtriumMaterial {
            base_color: AtriumMaterial::srgba_to_linear([0.25, 0.7, 0.95, 0.4]),
            metallic: 0.05,
            roughness: 0.1,
            alpha: AtriumAlpha::Blended,
            ..default()
        },
    ));
    // 5. Degenerate-scale entity must be skipped fail-closed without breaking rendering!
    app.world_mut().spawn((
        Mesh3d(Handle::default()),
        Transform::from_scale(Vec3::ZERO),
        AtriumMaterial::default(),
    ));
    // 6. Camera3d.
    app.world_mut().spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 0.4, 3.6).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // Render 3 frames: frame 1 uploads retained geometry/textures; frames 2-3 reuse cached handles.
    app.update();
    let uploaded_after_1 = app.world().resource::<AtriumFrameStats>().total_uploaded_bytes;
    app.update();
    app.update();

    let stats = app.world().resource::<AtriumFrameStats>().clone();
    assert_eq!(stats.last_error, None, "render error: {:?}", stats.last_error);
    assert_eq!(stats.frames_rendered, 3);
    assert!(
        stats.adapter_name.contains("atrium-native"),
        "expected atrium-native adapter, got {:?}",
        stats.adapter_name
    );
    assert_eq!(stats.last_extract.placements, 4);
    assert_eq!(stats.last_extract.skipped_invalid, 1);
    assert_eq!(stats.last_extract.lights, 2);
    assert_eq!(stats.last_extract.shadowed_spots, 1);
    assert_eq!(stats.last_extract.cached_meshes, 2);
    assert_eq!(stats.last_extract.cached_textures, 2);
    assert!(
        uploaded_after_1 > 0,
        "initial frame should upload retained scene buffers"
    );

    // Throttling thermal tier caps DRS below 100% while still outputting full 64x48 RGBA8!
    let decision = stats.last_quality_decision.expect("quality decision");
    assert!(
        decision.render_width < 64 && decision.render_height < 48,
        "expected Throttling DRS cap below 64x48, got {decision:?}"
    );
    let shown = stats.last_shown_rgba.as_ref().expect("shown rgba buffer");
    assert_eq!(shown.len(), 64 * 48 * 4);
    let distinct: HashSet<[u8; 3]> = shown
        .chunks_exact(4)
        .map(|px| [px[0], px[1], px[2]])
        .collect();
    assert!(
        distinct.len() > 10,
        "rendered Bevy frame must have rich shaded colours, only {} distinct RGB values",
        distinct.len()
    );

    // PPM export sanity check inside RAII TempDir (cleaned automatically on drop).
    let ppm_dir = TempDir::new("bevy-atrium-ppm");
    let ppm_path = ppm_dir.path().join("frame.ppm");
    write_rgba8_ppm(&ppm_path, 64, 48, shown).expect("write PPM");
    let ppm = std::fs::read(&ppm_path).expect("read PPM");
    let header = b"P6\n64 48\n255\n";
    assert!(ppm.starts_with(header));
    assert_eq!(ppm.len(), header.len() + 64 * 48 * 3);
}

#[test]
fn readback_free_benchmark_mode_skips_per_frame_copy_and_captures_on_demand() {
    let tc = build_toolchain();

    let mut cfg = AtriumNativeConfig::new(48, 36, &tc.shaders_dir);
    cfg.shadow_side = 64;
    cfg.keep_last_frame = false; // Enables Readback::None during timed frames.
    cfg.time_parts = true;
    cfg.transport = AtriumTransport::SpawnCpu {
        executor_bin: Some(tc.executor_bin.clone()),
        compiler_bin: Some(tc.compiler_bin.clone()),
        aot_path: Some(tc.aot_path.clone()),
        target: Some(ShaderTarget::Gfx1036),
        cache_dir: None,
    };

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        AtriumNativePlugin::new(cfg),
    ));

    let cube_h = {
        let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
        meshes.add(Cuboid::new(1.5, 1.5, 1.5))
    };
    app.world_mut().spawn((
        DirectionalLight {
            illuminance: 15_000.0,
            ..default()
        },
        Transform::from_xyz(4.0, 6.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    app.world_mut().spawn((
        Mesh3d(cube_h),
        Transform::from_xyz(0.0, 0.0, 0.0),
        AtriumMaterial::pbr(AtriumMaterial::srgba_to_linear([0.9, 0.35, 0.2, 1.0]), 0.2, 0.4),
    ));
    app.world_mut().spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 0.8, 3.2).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // Fail-closed: capturing before any frame has rendered must return Err.
    assert!(
        capture_last_frame(app.world_mut()).is_err(),
        "capture_last_frame must fail closed before any frame renders"
    );

    for _ in 0..3 {
        app.update();
    }

    refresh_timing_stats(app.world_mut());
    let stats = app.world().resource::<AtriumFrameStats>().clone();
    assert_eq!(stats.last_error, None);
    assert_eq!(stats.frames_rendered, 3);
    assert!(
        stats.last_shown_rgba.is_none(),
        "Readback::None must not populate last_shown_rgba during timed frames"
    );
    let cpu_parts = stats.cpu_parts.expect("time_parts must populate cpu_parts");
    assert_eq!(cpu_parts[1].0, 3, "expected 3 timed scene passes, got {:?}", cpu_parts);
    assert_eq!(
        cpu_parts[3].0, 0,
        "expected 0 per-frame readbacks before capture_last_frame, got {:?}",
        cpu_parts
    );

    // On-demand final-frame capture fetches the already-rendered frame without re-rendering.
    let captured = capture_last_frame(app.world_mut()).expect("on-demand capture_last_frame");
    assert_eq!(captured.len(), 48 * 36 * 4);
    let distinct: HashSet<[u8; 3]> = captured
        .chunks_exact(4)
        .map(|px| [px[0], px[1], px[2]])
        .collect();
    assert!(
        distinct.len() >= 4,
        "captured frame must contain shaded pixels, only {} distinct RGB",
        distinct.len()
    );
    let lit = captured
        .chunks_exact(4)
        .filter(|px| (px[0] | px[1] | px[2]) != 0)
        .count();
    assert!(lit > 48 * 36 / 2, "captured frame must be lit, got {lit}");
    // Positive control: the single on-demand capture increments cpu_parts[3] (read) from 0 to 1.
    refresh_timing_stats(app.world_mut());
    let after = app
        .world()
        .resource::<AtriumFrameStats>()
        .cpu_parts
        .expect("cpu_parts after capture");
    assert_eq!(
        after[3].0, 1,
        "expected exactly 1 readback after on-demand capture_last_frame, got {:?}",
        after
    );

    // Move camera and render frame 4: previously cached last_shown_rgba must be invalidated
    // so a subsequent capture_last_frame fetches fresh frame 4 instead of stale frame 3.
    {
        let mut cam_q = app.world_mut().query_filtered::<&mut Transform, With<Camera3d>>();
        for mut tf in cam_q.iter_mut(app.world_mut()) {
            *tf = Transform::from_xyz(3.2, 2.0, -1.5).looking_at(Vec3::ZERO, Vec3::Y);
        }
    }
    app.update();
    assert!(
        app.world()
            .resource::<AtriumFrameStats>()
            .last_shown_rgba
            .is_none(),
        "rendering a new frame with keep_last_frame=false must invalidate prior on-demand capture"
    );
    let captured_next = capture_last_frame(app.world_mut()).expect("second on-demand capture");
    assert_ne!(
        captured_next, captured,
        "second capture_last_frame after camera move must not return stale pixels"
    );
    refresh_timing_stats(app.world_mut());
    let after2 = app
        .world()
        .resource::<AtriumFrameStats>()
        .cpu_parts
        .expect("cpu_parts after second capture");
    assert_eq!(after2[3].0, 2, "expected 2 total on-demand readbacks, got {:?}", after2);
}

#[test]
#[cfg(any(target_os = "freebsd", target_os = "linux"))]
fn frescod_socket_present_delivers_shm_frames_and_preserves_hand_over_on_close() {
    use aqueduct::{flag, CLASS_DISPLAY};
    use fresco_protocol::{
        control::*, decode, encode as wire, DisplayInfoResponse, SlotReleasedEvent,
        SlotSetShmPayload, WindowCloseRequestedEvent, WindowCreateReply,
    };
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    let tc = build_toolchain();

    let tmp_dir = std::env::temp_dir().join(format!(
        "bevy-atrium-fresco-present-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let sock_path = tmp_dir.join("frescod.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind mock frescod socket");

    let compositor = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut c = aqueduct::Connection::wrap(stream).expect("wrap conn");
        let create = c.recv_message().expect("window create");
        assert_eq!(create.op, OP_WINDOW_CREATE);
        let id = 11u32;
        let reply = wire(&WindowCreateReply {
            window_id: id,
            scale_milli: 1000,
        })
        .unwrap();
        c.send_message(CLASS_DISPLAY, OP_WINDOW_CREATE, flag::IS_RESPONSE, &reply)
            .unwrap();
        let mut shm_frames = 0usize;
        while let Ok(m) = c.recv_message() {
            match m.op {
                OP_SCENE_FRAME_BEGIN | OP_SCENE_FRAME_END | OP_SCENE_NODE_SET => (),
                OP_SLOT_SET_SHM => {
                    let p: SlotSetShmPayload = decode(&m.payload).unwrap();
                    let _ = c.take_fds(1).unwrap();
                    shm_frames += 1;
                    let rel = SlotReleasedEvent {
                        window_id: id,
                        slot_id: p.slot_id,
                        buffer_index: p.buffer_index,
                        seq: p.seq,
                    };
                    let _ = c.send_message(
                        CLASS_DISPLAY,
                        EV_SLOT_RELEASED,
                        flag::ASYNC_EVENT,
                        &wire(&rel).unwrap(),
                    );
                }
                OP_DISPLAY_INFO => {
                    let info = DisplayInfoResponse {
                        width: 640,
                        height: 480,
                        reserved_top: 24,
                        refresh_mhz: 60000,
                        scale_milli: 1000,
                    };
                    let _ = c.send_message(
                        CLASS_DISPLAY,
                        OP_DISPLAY_INFO,
                        flag::IS_RESPONSE,
                        &wire(&info).unwrap(),
                    );
                }
                OP_WINDOW_PRESENT => {
                    if shm_frames >= 4 {
                        let close = WindowCloseRequestedEvent { window_id: id };
                        let _ = c.send_message(
                            CLASS_DISPLAY,
                            EV_WINDOW_CLOSE_REQUESTED,
                            flag::ASYNC_EVENT,
                            &wire(&close).unwrap(),
                        );
                    }
                }
                _ => (),
            }
        }
        shm_frames
    });

    let mut cfg = AtriumNativeConfig::new(48, 36, &tc.shaders_dir);
    cfg.transport = AtriumTransport::SpawnCpu {
        executor_bin: Some(tc.executor_bin.clone()),
        compiler_bin: Some(tc.compiler_bin.clone()),
        aot_path: Some(tc.aot_path.clone()),
        target: Some(ShaderTarget::Gfx1036),
        cache_dir: None,
    };
    cfg.shadow_side = 64;
    cfg.keep_last_frame = false;
    cfg.time_parts = true;
    cfg.present = bevy_atrium::AtriumPresentTarget::FrescoSocket {
        socket_path: sock_path.clone(),
        title: "Bevy SHM E2E".to_string(),
    };

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        AtriumNativePlugin::new(cfg),
    ));

    let mesh = app
        .world_mut()
        .resource_mut::<Assets<Mesh>>()
        .add(Mesh::from(Cuboid::new(1.0, 1.0, 1.0)));
    app.world_mut().spawn((
        Mesh3d(mesh),
        AtriumMaterial::pbr([0.2, 0.7, 0.4, 1.0], 0.0, 0.5),
        Transform::from_xyz(0.0, 0.0, 0.0),
    ));
    app.world_mut().spawn((
        DirectionalLight {
            illuminance: 20_000.0,
            ..default()
        },
        Transform::from_xyz(2.0, 4.0, 2.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    app.world_mut().spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 0.8, 3.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    for _ in 0..8 {
        app.update();
        if app.world().resource::<AtriumFrameStats>().window_closed {
            break;
        }
    }

    // Even after WindowClose dropped the live Display handle, refresh_timing_stats must
    // preserve the recorded SHM present_hand_over histogram instead of clearing it to None.
    refresh_timing_stats(app.world_mut());
    let stats = app.world().resource::<AtriumFrameStats>().clone();
    assert_eq!(stats.last_error, None);
    assert!(stats.window_closed, "expected WindowClose to set window_closed=true");
    assert!(stats.frames_presented >= 3, "expected >=3 presented frames, got {}", stats.frames_presented);
    assert!(stats.present_shared_memory, "expected SHM presentation");
    let (ho_count, _) = stats
        .present_hand_over
        .expect("present_hand_over must be preserved after window close");
    assert!(
        ho_count >= 2,
        "expected >=2 hand-over samples preserved after close, got {ho_count}"
    );
    assert!(
        app.should_exit().is_some(),
        "WindowClose must emit AppExit::Success"
    );

    drop(app);
    let shm_frames = compositor.join().expect("join mock compositor");
    assert!(shm_frames >= 3, "compositor should receive >=3 SHM frames, got {shm_frames}");
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn visbuf_matches_forward_on_bevy_pbr_cutout_translucent_and_lights() {
    let tc = build_toolchain();

    let render_arm = |visbuf: bool| -> Vec<u8> {
        let mut cfg = AtriumNativeConfig::new(64, 48, &tc.shaders_dir);
        cfg.shadow_side = 64;
        cfg.depth_prepass = true;
        cfg.visbuf = visbuf;
        cfg.keep_last_frame = true;
        cfg.time_parts = true;
        cfg.transport = AtriumTransport::SpawnCpu {
            executor_bin: Some(tc.executor_bin.clone()),
            compiler_bin: Some(tc.compiler_bin.clone()),
            aot_path: Some(tc.aot_path.clone()),
            target: Some(ShaderTarget::Gfx1036),
            cache_dir: None,
        };

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::asset::AssetPlugin::default(),
            bevy::mesh::MeshPlugin,
            bevy::image::ImagePlugin::default(),
            AtriumNativePlugin::new(cfg),
        ));

        let (cube_h, plane_h) = {
            let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
            (
                meshes.add(Cuboid::new(1.4, 1.4, 1.4)),
                meshes.add(Plane3d::default().mesh().size(12.0, 12.0)),
            )
        };
        let checker_img = {
            let mut images = app.world_mut().resource_mut::<Assets<Image>>();
            let mut data = Vec::with_capacity(4 * 4 * 4);
            for y in 0..4u32 {
                for x in 0..4u32 {
                    let on = (x + y) % 2 == 0;
                    if on {
                        data.extend_from_slice(&[230, 140, 60, 255]);
                    } else {
                        data.extend_from_slice(&[40, 90, 210, 32]);
                    }
                }
            }
            images.add(Image::new(
                Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                TextureDimension::D2,
                data,
                TextureFormat::Rgba8UnormSrgb,
                RenderAssetUsages::MAIN_WORLD,
            ))
        };

        // Ground plane (near-plane-clipped vertices stress homogeneous barycentrics!),
        // bare PBR cube, textured cutout cube, and translucent trailing cube.
        app.world_mut().spawn((
            Mesh3d(plane_h),
            Transform::from_xyz(0.0, -1.0, 0.0),
            AtriumMaterial::pbr([0.22, 0.26, 0.30, 1.0], 0.0, 0.8),
        ));
        app.world_mut().spawn((
            Mesh3d(cube_h.clone()),
            Transform::from_xyz(-1.1, 0.0, 0.0),
            AtriumMaterial::pbr([0.85, 0.25, 0.2, 1.0], 0.3, 0.4),
        ));
        let mut cut_mat = AtriumMaterial::pbr([1.0, 1.0, 1.0, 1.0], 0.1, 0.5);
        cut_mat.base_color_texture = Some(checker_img);
        cut_mat.alpha = AtriumAlpha::Cutout(0.5);
        app.world_mut().spawn((
            Mesh3d(cube_h.clone()),
            Transform::from_xyz(1.1, 0.0, 0.0),
            cut_mat,
        ));
        let mut sheer_mat = AtriumMaterial::pbr([0.2, 0.85, 0.9, 0.45], 0.0, 0.2);
        sheer_mat.alpha = AtriumAlpha::Blended;
        app.world_mut().spawn((
            Mesh3d(cube_h),
            Transform::from_xyz(0.0, 0.2, 1.2).with_scale(Vec3::splat(0.65)),
            sheer_mat,
        ));

        app.world_mut().spawn((
            DirectionalLight {
                illuminance: 18_000.0,
                ..default()
            },
            Transform::from_xyz(4.0, 6.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
        ));
        app.world_mut().spawn((
            PointLight {
                intensity: 50_000.0,
                range: 12.0,
                color: Color::srgb(1.0, 0.75, 0.45),
                ..default()
            },
            Transform::from_xyz(-2.0, 2.5, 2.0),
        ));
        app.world_mut().spawn((
            Camera3d::default(),
            Transform::from_xyz(0.0, 1.2, 4.2).looking_at(Vec3::ZERO, Vec3::Y),
        ));

        app.update();
        let stats = app.world().resource::<AtriumFrameStats>().clone();
        assert_eq!(stats.last_error, None, "visbuf={visbuf} render error");
        assert_eq!(stats.frames_rendered, 1);
        stats.last_shown_rgba.expect("last_shown_rgba")
    };

    let fwd = render_arm(false);
    let vb = render_arm(true);
    assert_eq!(fwd.len(), 64 * 48 * 4);
    assert_eq!(fwd.len(), vb.len());

    let distinct: HashSet<[u8; 3]> = vb
        .chunks_exact(4)
        .map(|px| [px[0], px[1], px[2]])
        .collect();
    assert!(
        distinct.len() > 15,
        "VisBuf Bevy frame must have rich shaded colours, got {} distinct RGBs",
        distinct.len()
    );

    let max_diff = fwd
        .iter()
        .zip(vb.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_diff <= 1,
        "Bevy VisBuf vs Forward max sRGB channel diff {max_diff} exceeds 1 LSB"
    );
}

#[test]
fn auto_batching_reduces_draws_uploads_zero_on_steady_frames_and_matches_unbatched() {
    let tc = build_toolchain();

    let render_arm = |auto_batch: bool| -> (Vec<u8>, AtriumFrameStats, u64) {
        let mut cfg = AtriumNativeConfig::new(64, 48, &tc.shaders_dir);
        cfg.shadow_side = 128;
        cfg.depth_prepass = true;
        cfg.auto_batch = auto_batch;
        cfg.transport = AtriumTransport::SpawnCpu {
            executor_bin: Some(tc.executor_bin.clone()),
            compiler_bin: Some(tc.compiler_bin.clone()),
            aot_path: Some(tc.aot_path.clone()),
            target: Some(ShaderTarget::Gfx1036),
            cache_dir: None,
        };

        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            bevy::asset::AssetPlugin::default(),
            bevy::mesh::MeshPlugin,
            bevy::image::ImagePlugin::default(),
            AtriumNativePlugin::new(cfg),
        ));

        let (plane_h, cube_h) = {
            let mut meshes = app.world_mut().resource_mut::<Assets<Mesh>>();
            (
                meshes.add(Mesh::from(Plane3d::default().mesh().size(12.0, 12.0))),
                meshes.add(Mesh::from(Cuboid::new(0.55, 0.55, 0.55))),
            )
        };
        let checker_img = {
            let mut images = app.world_mut().resource_mut::<Assets<Image>>();
            let mut data = Vec::with_capacity(4 * 4 * 4);
            for y in 0..4u32 {
                for x in 0..4u32 {
                    let keep = (x + y) % 2 == 0;
                    data.extend_from_slice(if keep {
                        &[220, 200, 90, 255]
                    } else {
                        &[0, 0, 0, 0]
                    });
                }
            }
            images.add(Image::new(
                Extent3d {
                    width: 4,
                    height: 4,
                    depth_or_array_layers: 1,
                },
                TextureDimension::D2,
                data,
                TextureFormat::Rgba8UnormSrgb,
                RenderAssetUsages::MAIN_WORLD,
            ))
        };

        // Singleton ground plane (stays unbatched).
        app.world_mut().spawn((
            Mesh3d(plane_h),
            Transform::from_xyz(0.0, -1.0, 0.0),
            AtriumMaterial::pbr([0.22, 0.26, 0.30, 1.0], 0.0, 0.8),
        ));
        // 6 opaque cubes sharing one material -> collapses into 1 InBatch.
        let red_mat = AtriumMaterial::pbr([0.85, 0.25, 0.2, 1.0], 0.3, 0.4);
        for i in 0..6 {
            let x = -1.75 + (i as f32) * 0.7;
            app.world_mut().spawn((
                Mesh3d(cube_h.clone()),
                Transform::from_xyz(x, -0.4, -0.4),
                red_mat.clone(),
            ));
        }
        // 4 textured cutout cubes sharing one material -> collapses into 1 InBatch.
        let mut cut_mat = AtriumMaterial::pbr([1.0, 1.0, 1.0, 1.0], 0.1, 0.5);
        cut_mat.base_color_texture = Some(checker_img);
        cut_mat.alpha = AtriumAlpha::Cutout(0.5);
        for i in 0..4 {
            let x = -1.2 + (i as f32) * 0.8;
            app.world_mut().spawn((
                Mesh3d(cube_h.clone()),
                Transform::from_xyz(x, 0.45, 0.2),
                cut_mat.clone(),
            ));
        }
        // 2 translucent cubes sharing one material -> must stay unbatched for back-to-front sorting.
        let mut sheer_mat = AtriumMaterial::pbr([0.2, 0.85, 0.9, 0.45], 0.0, 0.2);
        sheer_mat.alpha = AtriumAlpha::Blended;
        for i in 0..2 {
            app.world_mut().spawn((
                Mesh3d(cube_h.clone()),
                Transform::from_xyz(-0.5 + (i as f32) * 1.0, 0.1, 1.1)
                    .with_scale(Vec3::splat(0.6)),
                sheer_mat.clone(),
            ));
        }

        app.world_mut().spawn((
            DirectionalLight {
                illuminance: 18_000.0,
                ..default()
            },
            Transform::from_xyz(4.0, 6.0, 5.0).looking_at(Vec3::ZERO, Vec3::Y),
        ));
        app.world_mut().spawn((
            Camera3d::default(),
            Transform::from_xyz(0.0, 1.2, 4.4).looking_at(Vec3::ZERO, Vec3::Y),
        ));

        app.update();
        let after_f1 = app.world().resource::<AtriumFrameStats>().total_uploaded_bytes;
        app.update();
        let stats = app.world().resource::<AtriumFrameStats>().clone();
        assert_eq!(stats.last_error, None, "auto_batch={auto_batch} render error");
        assert_eq!(stats.frames_rendered, 2);
        let f2_uploaded = stats.total_uploaded_bytes - after_f1;
        let rgba = stats.last_shown_rgba.clone().expect("last_shown_rgba");
        (rgba, stats, f2_uploaded)
    };

    let (unbatched_rgba, unbatched_stats, unbatched_f2_up) = render_arm(false);
    let (batched_rgba, batched_stats, batched_f2_up) = render_arm(true);

    // 1 ground + 6 opaque + 4 cutout + 2 blended = 13 placements.
    assert_eq!(unbatched_stats.last_extract.placements, 13);
    assert_eq!(unbatched_stats.last_extract.batches, 0);
    assert_eq!(unbatched_stats.last_extract.draw_units, 13);

    // Batched: 2 batches (6 opaque + 4 cutout = 10 instances) + 1 ground + 2 blended = 5 draw units.
    assert_eq!(batched_stats.last_extract.placements, 13);
    assert_eq!(batched_stats.last_extract.batches, 2);
    assert_eq!(batched_stats.last_extract.batched_instances, 10);
    assert_eq!(batched_stats.last_extract.draw_units, 5);
    assert_eq!(
        unbatched_f2_up, 0,
        "steady unbatched frame must upload 0 bytes"
    );
    assert_eq!(
        batched_f2_up, 0,
        "steady batched frame must retain persistent batch node IDs and upload 0 bytes"
    );

    // Pixel parity: auto-instanced frame must match unbatched output within <= 1 LSB
    // (f32 vs f64 clip*world vertex transform rounding at triangle edges).
    assert_eq!(unbatched_rgba.len(), batched_rgba.len());
    let mut max_diff = 0u8;
    let mut differing_pixels = 0usize;
    for (a, b) in unbatched_rgba.chunks_exact(4).zip(batched_rgba.chunks_exact(4)) {
        let px_diff = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0);
        max_diff = max_diff.max(px_diff);
        if px_diff > 0 {
            differing_pixels += 1;
        }
    }
    let total_pixels = unbatched_rgba.len() / 4;
    assert!(
        max_diff <= 1,
        "auto-batched vs unbatched max channel diff {max_diff} (differing {differing_pixels}/{total_pixels})"
    );
}

#[test]
fn animated_material_batch_nodes_do_not_leak_or_exhaust() {
    let mut world = World::new();
    let mut meshes = Assets::<Mesh>::default();
    let cube_h = meshes.add(Mesh::from(Cuboid::new(1.0, 1.0, 1.0)));
    world.insert_resource(meshes);
    world.insert_resource(Assets::<Image>::default());
    world.insert_resource(RetainedAssetCache::default());

    world.spawn((
        Camera3d::default(),
        Transform::from_xyz(0.0, 1.0, 4.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));
    let e1 = world
        .spawn((
            Mesh3d(cube_h.clone()),
            Transform::from_xyz(-1.0, 0.0, 0.0),
            AtriumMaterial::pbr([0.5, 0.5, 0.5, 1.0], 0.0, 0.5),
        ))
        .id();
    let e2 = world
        .spawn((
            Mesh3d(cube_h),
            Transform::from_xyz(1.0, 0.0, 0.0),
            AtriumMaterial::pbr([0.5, 0.5, 0.5, 1.0], 0.0, 0.5),
        ))
        .id();

    // Animate material scalar across > MAX_AUTO_BATCHES * 4 (2048) distinct keys;
    // inactive keys must be pruned every frame so batching never exhausts.
    for frame in 0..2200u32 {
        let r = (frame as f32) / 2200.0;
        let mat = AtriumMaterial::pbr([r, 0.4, 0.6, 1.0], 0.1, 0.5);
        *world.entity_mut(e1).get_mut::<AtriumMaterial>().unwrap() = mat.clone();
        *world.entity_mut(e2).get_mut::<AtriumMaterial>().unwrap() = mat;

        let (_snap, stats) = extract_snapshot(&mut world, 128, 128).expect("extract");
        assert_eq!(
            stats.batches, 1,
            "frame {frame}: auto-batching must never exhaust on animated materials"
        );
        assert_eq!(stats.batched_instances, 2);
        assert_eq!(stats.draw_units, 1);
    }
}
