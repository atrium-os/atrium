//! Stage 1 Track A (Step 1.1) integration tests:
//! - Reverse-Z depth pre-pass A/B parity across all Ludus surface kinds
//! - Strict `PipelineDesc` / `Pass` validation for `depth_only`, `depth_equal`, `depth_prepass`
//! - Hardware GPU timestamp queries, positive-control calibration, and `valid_bits == 0` degradation
//! - `ludus-worker` `--depth-prepass`, `--time-parts`, env fallbacks, and `gpu-parts-us` logging
//!
//! Needs `sh ludus-render/shaders/build.sh` first.

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use aqueduct::{envelope, flag, Header};
use fresco_3d::{
    cook_geometry, Alpha, Emitter, EmitterParams, Finish, Geometry, GeometryAssetParams,
    GeometryParams, GeometrySurface, InBatch, LightParams, MaterialParams, ModelParams,
    PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, Pose, PoseParams,
    Snapshot, Stage, Staged, SunParams, Texture, ACCEPT, BLEND_ADD, BLEND_OVER, CAMERA,
    ENVIRONMENT, FRAME, GEOMETRY_ASSET, HAS_SKIN, HELLO, MATERIAL, MAX_RECORD, MODEL, QUIT, SUN,
};
use fresco_protocol::{control, SceneNodeSetPayload, CLASS_DISPLAY};
use ludus_render::device::{
    Blend, BufferUse, Device, Draw, Error, Pass, PipelineDesc, Readback,
};
use ludus_render::vulkan::Vulkan;
use ludus_render::{Renderer, ShaderFiles};

const WIDTH: u32 = 256;
const HEIGHT: u32 = 144;

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ludus-stage1-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn put(&self, bytes: &[u8]) -> [u8; 32] {
        let hash = aqueduct::cas::hash(bytes);
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::write(self.0.join(name), bytes).unwrap();
        hash
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_renderer(w: u32, h: u32) -> Renderer<Vulkan> {
    let files = ShaderFiles::read(&common::shaders())
        .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
    let device = Vulkan::new(w, h).expect("a Vulkan adapter");
    common::adapter(&device.name());
    Renderer::new(device, &files.shaders(), 512).unwrap()
}

fn camera() -> PhysicalCameraParams {
    PhysicalCameraParams {
        origin: [0.15, 0.1, 4.0],
        lower_left: [-1.6 + 0.15, -0.9 + 0.1, 2.0],
        horizontal: [3.2, 0.0, 0.0],
        vertical: [0.0, 1.8, 0.0],
    }
}

fn sun(direction: [f32; 3]) -> SunParams {
    let len = direction.iter().map(|x| x * x).sum::<f32>().sqrt();
    SunParams { direction: direction.map(|x| x / len), irradiance: [3.0, 2.8, 2.4] }
}

fn finish(metallic: f32, roughness: f32) -> Finish {
    Finish {
        metallic,
        roughness,
        normal_scale: 1.0,
        occlusion_strength: 1.0,
        emissive: [0.0; 3],
        metallic_roughness: None,
        normal: None,
        occlusion: None,
        emissive_texture: None,
        opacity: 1.0,
        alpha: Alpha::Opaque,
    }
}

fn card() -> Arc<Geometry> {
    Arc::new(Geometry {
        declared: GeometryParams { vertices: 4, triangles: 2, streams: 0 },
        asset: None,
        positions: vec![[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        normals: vec![[0., 0., 1.]; 4],
        uvs: vec![[0., 1.], [1., 1.], [1., 0.], [0., 0.]],
        skin: Vec::new(),
        joints: 0,
    })
}

fn skinned_card() -> Arc<Geometry> {
    Arc::new(Geometry {
        declared: GeometryParams { vertices: 4, triangles: 2, streams: HAS_SKIN },
        asset: None,
        positions: vec![[-0.4, -0.4, 0.], [0.4, -0.4, 0.], [0.4, 0.4, 0.], [-0.4, 0.4, 0.]],
        triangles: vec![[0, 1, 2], [0, 2, 3]],
        normals: vec![[0., 0., 1.]; 4],
        uvs: vec![[0., 1.], [1., 1.], [1., 0.], [0., 0.]],
        skin: vec![
            [0, 1, 0, 0, 255, 0, 0, 0],
            [0, 1, 0, 0, 180, 75, 0, 0],
            [0, 1, 0, 0, 75, 180, 0, 0],
            [0, 1, 0, 0, 0, 255, 0, 0],
        ],
        joints: 2,
    })
}

fn checker_texture(cutout: bool) -> Arc<Texture> {
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32u32 {
        for x in 0..32u32 {
            let odd = (x / 8 + y / 8) % 2 == 1;
            let a = if cutout && !odd { 0 } else { 255 };
            rgba.extend_from_slice(&[if odd { 230 } else { 80 }, 160, 110, a]);
        }
    }
    Arc::new(Texture { width: 32, height: 32, rgba, asset: [0; 32] })
}

fn placed(geometry: &Arc<Geometry>, reflectance: [f32; 3], rows: [[f32; 4]; 3]) -> GeometrySurface {
    GeometrySurface {
        geometry: geometry.clone(),
        surface: PhysicalSurfaceParams { mesh: 0, reflectance },
        world_from_mesh: Some(rows),
        texture: None,
        batch: None,
        pose: None,
        stage: None,
        finish: None,
    }
}

fn at(x: f32, y: f32, z: f32, s: f32) -> [[f32; 4]; 3] {
    [[s, 0., 0., x], [0., s, 0., y], [0., 0., s, z]]
}

fn rich_overdraw_scene() -> Snapshot {
    let quad = card();
    let arm = skinned_card();
    let solid_tex = checker_texture(false);
    let cut_tex = checker_texture(true);
    let toon_bytes = std::fs::read(common::shaders().join("toon.surface.spv"))
        .unwrap_or_else(|e| panic!("toon.surface.spv: {e}; run `sh ludus-render/shaders/build.sh`"));
    let toon_stage = Arc::new(Stage::from_bytes(&toon_bytes, [0x42; 32]).unwrap());

    // 1. Layered opaque walls to exercise reverse-Z overdraw rejection.
    let mut geometry = vec![
        placed(&quad, [0.3, 0.35, 0.4], at(0.0, 0.0, -1.6, 2.2)),
        placed(&quad, [0.5, 0.4, 0.3], at(0.0, 0.0, -1.1, 1.8)),
    ];

    // 2. Plain textured card.
    let mut tex_card = placed(&quad, [0.85, 0.85, 0.85], at(-0.9, -0.3, -0.4, 0.45));
    tex_card.texture = Some(solid_tex.clone());
    geometry.push(tex_card);

    // 3. Batched rows (4 instances at distinct depths, non-coplanar).
    for i in 0..4u32 {
        let mut inst = placed(&quad, [0.2 + 0.2 * i as f32, 0.7, 0.4], at(-0.7 + 0.45 * i as f32, 0.55, -0.2 + 0.08 * i as f32, 0.16));
        inst.batch = Some(InBatch {
            node: 90,
            row: i,
            base: [0.9, 0.9, 0.9],
            tint: [240 - 40 * i as u8, 180, 120, 255],
        });
        geometry.push(inst);
    }

    // 4. Skinned card.
    let pose = Arc::new(Pose {
        declared: PoseParams { joints: 2 },
        joints: vec![
            [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
            [[0.95, -0.31, 0., 0.1], [0.31, 0.95, 0., 0.05], [0., 0., 1., 0.]],
        ],
    });
    let mut rigged = placed(&arm, [0.8, 0.4, 0.6], at(0.85, 0.45, 0.0, 0.7));
    rigged.pose = Some((91, pose));
    geometry.push(rigged);

    // 5. PBR solid textured finish + bare finish.
    let mut pbr_tex = placed(&quad, [0.9, 0.85, 0.8], at(-0.3, -0.35, 0.15, 0.35));
    pbr_tex.texture = Some(solid_tex.clone());
    pbr_tex.finish = Some(finish(0.8, 0.25));
    geometry.push(pbr_tex);

    let mut pbr_bare = placed(&quad, [0.25, 0.75, 0.85], at(0.25, -0.35, 0.25, 0.3));
    pbr_bare.finish = Some(finish(0.1, 0.6));
    geometry.push(pbr_bare);

    // 6. Cut-out finish (textured checkerboard, plus absent & present bare cut-outs).
    let mut cutout = placed(&quad, [0.95, 0.9, 0.7], at(-0.1, 0.05, 0.6, 0.42));
    cutout.texture = Some(cut_tex);
    cutout.finish = Some(Finish { opacity: 1.0, alpha: Alpha::Cut(0.5), ..finish(0.0, 0.7) });
    geometry.push(cutout);

    let mut absent_cut = placed(&quad, [1.0, 0.0, 0.0], at(0.0, 0.0, 0.9, 0.25));
    absent_cut.finish = Some(Finish { opacity: 0.2, alpha: Alpha::Cut(0.5), ..finish(0.0, 0.5) });
    geometry.push(absent_cut);

    let mut present_cut = placed(&quad, [0.2, 0.9, 0.3], at(-1.05, 0.35, 0.45, 0.18));
    present_cut.finish = Some(Finish { opacity: 0.9, alpha: Alpha::Cut(0.5), ..finish(0.0, 0.5) });
    geometry.push(present_cut);

    // 7. Custom STAGE_ASSET (`toon.surface.spv`).
    let mut own = [0.0f32; 16];
    own[..2].copy_from_slice(&[3.0, 1.2]);
    own[4..7].copy_from_slice(&[0.15, 0.1, 0.3]);
    let mut toon = placed(&quad, [0.85, 0.6, 0.35], at(0.85, -0.3, 0.35, 0.36));
    toon.stage = Some(Staged { stage: toon_stage, own });
    geometry.push(toon);

    // 8. Blended finish (must stay out of depth pre-pass and keep CompareOp::GREATER).
    let mut pane = placed(&quad, [0.6, 0.85, 1.0], at(0.35, 0.1, 1.05, 0.45));
    pane.finish = Some(Finish { opacity: 0.35, alpha: Alpha::Blended, ..finish(0.0, 0.2) });
    geometry.push(pane);

    // 9. Point light + shadow-casting spot light.
    let dir = [-0.2f32, -0.3, -1.0];
    let len = dir.iter().map(|x| x * x).sum::<f32>().sqrt();
    let lights = vec![
        LightParams {
            position: [-0.8, 0.6, 1.8],
            power: [18.0, 14.0, 10.0],
            range: 8.0,
            spot: 0,
            direction: [0.; 3],
            cone: [0.; 2],
            shadow: 0,
        },
        LightParams {
            position: [0.6, 0.9, 2.2],
            power: [24.0, 22.0, 28.0],
            range: 10.0,
            spot: 1,
            direction: dir.map(|x| x / len),
            cone: [0.3, 0.65],
            shadow: 1,
        },
    ];

    // 10. Particles (both ADD and OVER, triggering show pass in Readback::Shown).
    let emitters = vec![
        Emitter {
            node: 200,
            texture: None,
            params: EmitterParams {
                origin: [-0.5, -0.2, 0.8],
                age: 0.6,
                rate: 25.0,
                lifetime: 1.5,
                direction: [0.0, 1.0, 0.0],
                spread: 0.15,
                speed: [0.6, 1.0],
                gravity: [0.0, -0.5, 0.0],
                size: [0.12, 0.04],
                colour: [[1.0, 0.6, 0.2, 0.9], [0.8, 0.2, 0.1, 0.0]],
                texture: 0,
                blend: BLEND_ADD,
                soft: true,
                seed: 7,
                ceiling: 48,
            },
        },
        Emitter {
            node: 201,
            texture: None,
            params: EmitterParams {
                origin: [0.4, -0.4, 0.75],
                age: 0.5,
                rate: 20.0,
                lifetime: 1.2,
                direction: [0.0, 1.0, 0.0],
                spread: 0.12,
                speed: [0.4, 0.8],
                gravity: [0.0, -0.2, 0.0],
                size: [0.14, 0.06],
                colour: [[0.3, 0.7, 1.0, 0.7], [0.2, 0.4, 0.9, 0.0]],
                texture: 0,
                blend: BLEND_OVER,
                soft: false,
                seed: 13,
                ceiling: 48,
            },
        },
    ];

    Snapshot {
        surfaces: Vec::new(),
        geometry,
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.25, 0.28, 0.32] },
        sun: Some(sun([0.4, 0.7, 0.6])),
        emitters,
        lights,
    }
}

#[test]
fn depth_prepass_matches_forward_across_all_surface_kinds() {
    let _alone = common::alone();
    let mut renderer = make_renderer(WIDTH, HEIGHT);
    assert!(
        renderer.depth_prepass(),
        "depth pre-pass defaults to on after Gate 1.1 (+14.5% silicon)"
    );

    let rich = rich_overdraw_scene();
    // Blended-only scene edge case: depth_prepass=true must skip empty pre-pass cleanly.
    let mut blended_only = Snapshot {
        surfaces: Vec::new(),
        geometry: vec![rich.geometry.last().unwrap().clone()],
        camera: camera(),
        environment: PhysicalEnvironmentParams { radiance: [0.2, 0.25, 0.3] },
        sun: None,
        emitters: Vec::new(),
        lights: Vec::new(),
    };
    blended_only.geometry[0].world_from_mesh = Some(at(0.0, 0.0, 0.5, 0.8));

    for (label, scene) in [("rich_overdraw", &rich), ("blended_only", &blended_only)] {
        // Readback::Check parity (float colour + exact visibility).
        renderer.set_readback(Readback::Check);
        renderer.set_depth_prepass(false);
        let forward = renderer.render(scene).unwrap();
        renderer.set_depth_prepass(true);
        let prepass = renderer.render(scene).unwrap();

        assert_eq!(forward.colour.len(), prepass.colour.len());
        assert_eq!(forward.visibility.len(), prepass.visibility.len());
        let vis_diff = forward
            .visibility
            .iter()
            .zip(&prepass.visibility)
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(vis_diff, 0, "{label}: visibility differed at {vis_diff} pixels");
        let max_err = forward
            .colour
            .iter()
            .zip(&prepass.colour)
            .flat_map(|(a, b)| (0..4).map(|c| (a[c] - b[c]).abs()))
            .fold(0.0f32, f32::max);
        assert!(max_err <= 1e-4, "{label}: Check colour max diff {max_err} > 1e-4");
        if label == "rich_overdraw" {
            let covered = forward.visibility.iter().filter(|v| v.is_some()).count();
            assert!(covered > (WIDTH * HEIGHT) as usize / 4, "scene should cover >25% of frame");
        }

        // Readback::Shown parity (8-bit sRGB bytes, including show pass with particles + blended pane).
        renderer.set_readback(Readback::Shown);
        renderer.set_depth_prepass(false);
        let forward_shown = renderer.render(scene).unwrap();
        renderer.set_depth_prepass(true);
        let prepass_shown = renderer.render(scene).unwrap();

        assert_eq!(forward_shown.shown.len(), (WIDTH * HEIGHT * 4) as usize);
        assert_eq!(forward_shown.shown.len(), prepass_shown.shown.len());
        let max_byte_diff = forward_shown
            .shown
            .iter()
            .zip(&prepass_shown.shown)
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert!(max_byte_diff <= 1, "{label}: Shown byte max diff {max_byte_diff} > 1");
    }
}

#[test]
fn depth_prepass_pipeline_validation_rejects_invalid_combinations() {
    let _alone = common::alone();
    let files = ShaderFiles::read(&common::shaders()).unwrap();
    let shaders = files.shaders();
    let mut device = Vulkan::new(64, 64).expect("a Vulkan adapter");
    common::adapter(&device.name());

    let opaque_depth = PipelineDesc {
        vertex: shaders.scene_vertex,
        fragment: None,
        vertex_stride: 32,
        normal_offset: Some(20),
        uv_offset: Some(12),
        draw_constants: 128,
        rows: false,
        skin: None,
        blend: None,
        show: false,
        own: false,
        finish: false,
        cut: false,
        depth_only: true,
        depth_equal: false,
    };
    let cut_depth = PipelineDesc {
        fragment: Some(shaders.depth_cut_fragment),
        finish: true,
        cut: true,
        ..opaque_depth
    };
    let scene_equal = PipelineDesc {
        vertex: shaders.scene_vertex,
        fragment: Some(shaders.scene_fragment),
        vertex_stride: 32,
        normal_offset: Some(20),
        uv_offset: Some(12),
        draw_constants: 128,
        rows: false,
        skin: None,
        blend: None,
        show: false,
        own: false,
        finish: false,
        cut: false,
        depth_only: false,
        depth_equal: true,
    };

    // Valid pipelines succeed.
    let depth_only_id = device.create_pipeline(&opaque_depth).unwrap();
    let _cut_depth_id = device.create_pipeline(&cut_depth).unwrap();
    let depth_equal_id = device.create_pipeline(&scene_equal).unwrap();
    let shadow_id = device
        .create_pipeline(&PipelineDesc {
            vertex: shaders.shadow_vertex,
            fragment: None,
            vertex_stride: 32,
            normal_offset: None,
            uv_offset: None,
            draw_constants: 64,
            rows: false,
            skin: None,
            blend: None,
            show: false,
            own: false,
            finish: false,
            cut: false,
            depth_only: false,
            depth_equal: false,
        })
        .unwrap();

    // Invalid `depth_only` combinations are rejected with Error::Invalid.
    let invalid_descs: [(&str, PipelineDesc<'_>); 12] = [
        ("depth_only + depth_equal", PipelineDesc { depth_equal: true, ..opaque_depth }),
        ("depth_only + show", PipelineDesc { show: true, ..opaque_depth }),
        ("depth_only + blend", PipelineDesc { blend: Some(Blend::Over), ..opaque_depth }),
        ("depth_only + own", PipelineDesc { own: true, ..opaque_depth }),
        (
            "depth_only + non-cut fragment",
            PipelineDesc { fragment: Some(shaders.scene_fragment), ..opaque_depth },
        ),
        ("depth_only + finish without cut", PipelineDesc { finish: true, ..opaque_depth }),
        ("depth_only + cut without fragment", PipelineDesc { fragment: None, ..cut_depth }),
        ("depth_only + cut without uv", PipelineDesc { uv_offset: None, ..cut_depth }),
        ("depth_equal + show", PipelineDesc { show: true, ..scene_equal }),
        ("depth_equal + blend", PipelineDesc { blend: Some(Blend::Add), ..scene_equal }),
        ("depth_equal + shadow (no fragment)", PipelineDesc { fragment: None, ..scene_equal }),
        ("depth_equal + shadow cut", PipelineDesc { cut: true, ..scene_equal }),
    ];
    for (name, desc) in invalid_descs {
        assert!(
            matches!(device.create_pipeline(&desc), Err(Error::Invalid(_))),
            "expected Error::Invalid for {name}"
        );
    }

    // Pass-level validation.
    let vb = device.create_buffer(BufferUse::Vertex, &[0u8; 3 * 32]).unwrap();
    let ib = device.create_buffer(BufferUse::Index, &[0u8; 12]).unwrap();
    let shadow_target = device.create_shadow_target(64).unwrap();
    // Draw the shadow target once so scene passes can legally sample it.
    device
        .render(&Pass {
            pipeline: shadow_id,
            shadow: shadow_target,
            clear: [0.; 4],
            frame_constants: &[],
            draws: &[],
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: &[],
        })
        .unwrap();

    let draw_with = |pipeline| Draw {
        vertices: vb,
        indices: ib,
        index_count: 3,
        constants: vec![0u8; 128],
        texture: None,
        pipeline,
        rows: None,
        joints: None,
        own: None,
    };

    // 1. depth_prepass non-empty on a shadow pass -> rejected.
    let pre_draw = draw_with(Some(depth_only_id));
    assert!(matches!(
        device.render(&Pass {
            pipeline: shadow_id,
            shadow: shadow_target,
            clear: [0.; 4],
            frame_constants: &[],
            draws: &[],
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: std::slice::from_ref(&pre_draw),
        }),
        Err(Error::Invalid(_))
    ));

    // 2. depth_only pipeline as Pass::pipeline -> rejected.
    assert!(matches!(
        device.render(&Pass {
            pipeline: depth_only_id,
            shadow: shadow_target,
            clear: [0.; 4],
            frame_constants: &[0u8; 128],
            draws: &[],
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: &[],
        }),
        Err(Error::Invalid(_))
    ));

    // 3. depth_only pipeline inside Pass::draws -> rejected.
    assert!(matches!(
        device.render(&Pass {
            pipeline: depth_equal_id,
            shadow: shadow_target,
            clear: [0.; 4],
            frame_constants: &[0u8; 128],
            draws: std::slice::from_ref(&pre_draw),
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: &[],
        }),
        Err(Error::Invalid(_))
    ));

    // 4. Non-depth_only pipeline (or None) inside Pass::depth_prepass -> rejected.
    for bad_pre in [draw_with(None), draw_with(Some(depth_equal_id))] {
        assert!(matches!(
            device.render(&Pass {
                pipeline: depth_equal_id,
                shadow: shadow_target,
                clear: [0.; 4],
                frame_constants: &[0u8; 128],
                draws: &[],
                show: None,
                lights: None,
                far_shadows: [None; 2],
                depth_prepass: std::slice::from_ref(&bad_pre),
            }),
            Err(Error::Invalid(_))
        ));
    }
}

#[test]
fn gpu_timestamps_measure_each_pass_and_calibrate_or_degrade_cleanly() {
    let _alone = common::alone();
    let mut renderer = make_renderer(WIDTH, HEIGHT);
    assert!(renderer.gpu_parts().is_none(), "gpu_parts must be None before time_parts");

    renderer.time_parts();
    let cal = renderer.calibrate_gpu_timestamps().unwrap();
    // Calibration must never pollute pass timing sample counts.
    if let Some(parts) = renderer.parts() {
        assert_eq!(parts.map(|p| p.0), [0, 0, 0, 0], "calibration must not pollute CPU parts");
    }
    if let Some(gp) = renderer.gpu_parts() {
        assert_eq!(
            [gp.shadow.0, gp.depth_prepass.0, gp.scene_colour.0, gp.show.0],
            [0, 0, 0, 0],
            "calibration must not pollute GPU parts"
        );
    }

    let scene = rich_overdraw_scene();
    renderer.set_readback(Readback::Shown);
    renderer.set_depth_prepass(false);
    renderer.render(&scene).unwrap();
    renderer.render(&scene).unwrap();

    match cal {
        Some(info) => {
            assert!((1..=64).contains(&info.valid_bits), "valid_bits={}", info.valid_bits);
            assert!(info.period_ns.is_finite() && info.period_ns > 0.0, "period_ns={}", info.period_ns);
            let ratio = info.calibration_ratio.expect("calibration_ratio must be Some");
            assert!(ratio.is_finite() && (0.1..=10.0).contains(&ratio), "calibration_ratio={ratio}");
            common::say(&format!(
                "stage1-gpu-timestamps: active valid_bits={} period_ns={:.3} ratio={:.4}",
                info.valid_bits, info.period_ns, ratio
            ));

            let gp_off = renderer.gpu_parts().expect("gpu_parts active");
            assert!(gp_off.shadow.0 >= 1, "expected shadow GPU timestamps");
            assert_eq!(gp_off.depth_prepass.0, 0, "no prepass samples when depth_prepass=false");
            assert_eq!(gp_off.scene_colour.0, 2, "expected 2 scene_colour samples");
            assert_eq!(gp_off.show.0, 2, "expected 2 show samples");
            for (name, (_, [p10, med, p90])) in [
                ("shadow", gp_off.shadow),
                ("scene_colour", gp_off.scene_colour),
                ("show", gp_off.show),
            ] {
                assert!(p10 <= med && med <= p90, "{name}: percentiles out of order {p10}/{med}/{p90}");
            }

            renderer.set_depth_prepass(true);
            renderer.render(&scene).unwrap();
            renderer.render(&scene).unwrap();
            let gp_on = renderer.gpu_parts().expect("gpu_parts active");
            assert_eq!(gp_on.depth_prepass.0, 2, "expected 2 depth_prepass samples");
            assert_eq!(gp_on.scene_colour.0, 4, "expected 4 scene_colour samples");
            assert_eq!(gp_on.show.0, 4, "expected 4 show samples");
            let cpu_parts = renderer.parts().unwrap();
            assert_eq!(cpu_parts[1].0, gp_on.scene_colour.0, "CPU and GPU scene counts match");
        }
        None => {
            common::say("stage1-gpu-timestamps: unavailable");
            assert!(renderer.gpu_timestamp_info().is_none());
            assert!(renderer.gpu_parts().is_none());
        }
    }

    // Unconditional end-to-end test of the `timestamp_valid_bits == 0` degradation path.
    // Release the previous device first so single-owner hardware queues never overlap.
    drop(renderer);
    let files = ShaderFiles::read(&common::shaders()).unwrap();
    let degraded_dev = Vulkan::without_gpu_timestamps(128, 72).expect("Vulkan without timestamps");
    let mut degraded = Renderer::new(degraded_dev, &files.shaders(), 256).unwrap();
    assert!(degraded.gpu_timestamp_info().is_none());
    assert!(degraded.calibrate_gpu_timestamps().unwrap().is_none());
    degraded.time_parts();
    assert!(degraded.gpu_parts().is_none());
    degraded.set_readback(Readback::Check);
    degraded.set_depth_prepass(false);
    let f_deg_off = degraded.render(&scene).unwrap();
    degraded.set_depth_prepass(true);
    let f_deg_on = degraded.render(&scene).unwrap();
    assert!(degraded.gpu_parts().is_none());
    assert_eq!(degraded.parts().unwrap()[1].0, 2);
    drop(degraded);

    let ref_dev = Vulkan::new(128, 72).expect("Vulkan adapter");
    let mut reference = Renderer::new(ref_dev, &files.shaders(), 256).unwrap();
    reference.set_readback(Readback::Check);
    reference.set_depth_prepass(false);
    let f_ref_off = reference.render(&scene).unwrap();
    reference.set_depth_prepass(true);
    let f_ref_on = reference.render(&scene).unwrap();
    assert_eq!(f_deg_off.colour.len(), f_ref_off.colour.len());
    assert!(f_deg_off.colour == f_ref_off.colour, "degraded forward pixels must match bit-for-bit");
    assert!(f_deg_on.colour == f_ref_on.colour, "degraded prepass pixels must match bit-for-bit");
}

fn wire_set<T: serde::Serialize>(app: &mut UnixStream, node_id: u32, op_id: u32, value: T) {
    let payload = fresco_protocol::encode(&SceneNodeSetPayload {
        node_id,
        op_id,
        params: fresco_protocol::encode(&value).unwrap(),
    })
    .unwrap();
    let h = Header::new(CLASS_DISPLAY, control::OP_SCENE_NODE_SET, 0, payload.len() as u32);
    envelope::write_message(app, h, &payload).unwrap();
}

fn wire_ask(app: &mut UnixStream, op: u16, payload: &[u8]) {
    let h = Header::new(CLASS_DISPLAY, op, flag::RESPONSE_EXPECTED, payload.len() as u32);
    envelope::write_message(app, h, payload).unwrap();
    app.flush().unwrap();
}

fn wire_reply(app: &mut UnixStream, op: u16) -> (u16, Vec<u8>) {
    let mut buf = [0u8; MAX_RECORD];
    loop {
        let (h, p) = envelope::read_message(app, &mut buf).unwrap();
        if h.op == FRAME && h.flags == 0 {
            continue;
        }
        assert_eq!(h.op, op);
        return (h.flags, p.to_vec());
    }
}

fn run_worker_case(
    assets: &TempDir,
    mesh_hash: [u8; 32],
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
    dump: Option<&std::path::Path>,
    expect_ok: bool,
) -> (std::process::ExitStatus, String) {
    let (mut app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ludus-worker"));
    cmd.args(["--token", "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a", "--generation", "1"])
        .args(["--scene-limit", "1048576", "--extent", "160x90", "--shadow-side", "256"])
        .arg("--shaders")
        .arg(common::shaders())
        .arg("--assets")
        .arg(&assets.0)
        .args(extra_args)
        .env_remove("LUDUS_DEPTH_PREPASS")
        .env_remove("LUDUS_TIME_PARTS");
    if let Some(dump) = dump {
        cmd.arg("--dump-last").arg(dump);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let child = cmd
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(worker)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Drop `cmd` immediately so the parent closes its copy of the `worker` socket fd.
    drop(cmd);

    if expect_ok {
        wire_ask(&mut app, HELLO, &[]);
        let (_, handle) = wire_reply(&mut app, HELLO);
        wire_set(&mut app, 1, CAMERA, camera());
        wire_set(&mut app, 2, ENVIRONMENT, PhysicalEnvironmentParams { radiance: [0.25, 0.3, 0.35] });
        wire_set(&mut app, 3, SUN, sun([0.4, 0.7, 0.6]));
        wire_set(&mut app, 4, GEOMETRY_ASSET, GeometryAssetParams { hash: mesh_hash });
        wire_set(&mut app, 5, MATERIAL, MaterialParams { base_colour: [0.8, 0.3, 0.2], base_colour_texture: 0 });
        wire_set(&mut app, 6, MATERIAL, MaterialParams { base_colour: [0.2, 0.6, 0.85], base_colour_texture: 0 });
        wire_set(
            &mut app,
            7,
            MODEL,
            ModelParams {
                geometry: 4,
                material: 5,
                world_from_mesh: [[1.4, 0., 0., 0.], [0., 1.0, 0., 0.], [0., 0., 1., -1.0]],
            },
        );
        wire_set(
            &mut app,
            8,
            MODEL,
            ModelParams {
                geometry: 4,
                material: 6,
                world_from_mesh: [[0.7, 0., 0., 0.1], [0., 0.6, 0., 0.], [0., 0., 1., 0.2]],
            },
        );
        for f in 0u64..2 {
            let mut payload = handle.clone();
            payload.extend_from_slice(&f.to_le_bytes());
            wire_ask(&mut app, ACCEPT, &payload);
            let (flags, _) = wire_reply(&mut app, ACCEPT);
            assert_eq!(flags, flag::IS_RESPONSE);
        }
        wire_ask(&mut app, QUIT, &[]);
        let (flags, _) = wire_reply(&mut app, QUIT);
        assert_eq!(flags, flag::IS_RESPONSE);
    } else {
        drop(app);
    }

    let out = child.wait_with_output().unwrap();
    (out.status, String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn worker_cli_and_env_toggle_depth_prepass_and_log_gpu_parts() {
    let _alone = common::alone();
    let dir = TempDir::new("worker-cli");
    let positions = [[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]];
    let uvs = [[0., 1.], [1., 1.], [1., 0.], [0., 0.]];
    let mesh_hash = dir.put(&cook_geometry(&positions, &[[0, 1, 2], [0, 2, 3]], None, Some(&uvs)).unwrap());

    let dump_off = dir.0.join("arm-off.rgba32f");
    let dump_on = dir.0.join("arm-on.rgba32f");

    // Case A: --depth-prepass off --time-parts on
    let (st_a, err_a) = run_worker_case(
        &dir,
        mesh_hash,
        &["--depth-prepass", "off", "--time-parts", "on"],
        &[],
        Some(&dump_off),
        true,
    );
    assert!(st_a.success(), "case A failed:\n{err_a}");
    assert!(err_a.contains("ludus-worker: depth-prepass: off"), "missing arm line:\n{err_a}");
    assert!(err_a.contains("ludus-worker: parts-us "), "missing parts-us:\n{err_a}");
    assert!(err_a.contains("ludus-worker: gpu-timestamps "), "missing gpu-timestamps:\n{err_a}");
    assert!(err_a.contains("ludus-worker: gpu-parts-us "), "missing gpu-parts-us:\n{err_a}");

    // Case B: --depth-prepass on --time-parts on
    let (st_b, err_b) = run_worker_case(
        &dir,
        mesh_hash,
        &["--depth-prepass", "on", "--time-parts", "on"],
        &[],
        Some(&dump_on),
        true,
    );
    assert!(st_b.success(), "case B failed:\n{err_b}");
    assert!(err_b.contains("ludus-worker: depth-prepass: on"), "missing arm line:\n{err_b}");
    assert!(err_b.contains("ludus-worker: parts-us "), "missing parts-us:\n{err_b}");
    assert!(err_b.contains("ludus-worker: gpu-parts-us "), "missing gpu-parts-us:\n{err_b}");
    if !err_b.contains("ludus-worker: gpu-parts-us unavailable") {
        assert!(
            !err_b.contains("depth-prepass 0 "),
            "expected non-zero depth-prepass GPU sample count:\n{err_b}"
        );
    }

    // Verify dumped RGBA32F frames match between Case A and Case B.
    let bytes_a = std::fs::read(&dump_off).unwrap();
    let bytes_b = std::fs::read(&dump_on).unwrap();
    assert_eq!(bytes_a.len(), 8 + 160 * 90 * 16);
    assert_eq!(bytes_a.len(), bytes_b.len());
    assert_eq!(&bytes_a[..8], &bytes_b[..8]);
    let floats_a: Vec<f32> = bytes_a[8..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_le_bytes(c))
        .collect();
    let floats_b: Vec<f32> = bytes_b[8..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| f32::from_le_bytes(c))
        .collect();
    let max_diff = floats_a
        .iter()
        .zip(&floats_b)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(max_diff <= 1e-4, "worker A/B dump mismatch: max_diff={max_diff}");

    // Case C: default depth-prepass is on (Gate 1.1 +14.5% silicon), and LUDUS_DEPTH_PREPASS=0 disables it.
    let (st_def, err_def) = run_worker_case(
        &dir,
        mesh_hash,
        &[],
        &[("LUDUS_TIME_PARTS", "1")],
        None,
        true,
    );
    assert!(st_def.success(), "case C default failed:\n{err_def}");
    assert!(err_def.contains("ludus-worker: depth-prepass: on"), "default depth-prepass should be on:\n{err_def}");
    assert!(err_def.contains("ludus-worker: parts-us "), "env time-parts ignored:\n{err_def}");
    assert!(err_def.contains("ludus-worker: gpu-parts-us "), "env gpu-parts-us missing:\n{err_def}");

    let (st_c, err_c) = run_worker_case(
        &dir,
        mesh_hash,
        &[],
        &[("LUDUS_DEPTH_PREPASS", "0"), ("LUDUS_TIME_PARTS", "1")],
        None,
        true,
    );
    assert!(st_c.success(), "case C env-off failed:\n{err_c}");
    assert!(err_c.contains("ludus-worker: depth-prepass: off"), "env depth-prepass=0 ignored:\n{err_c}");

    // Case D: invalid CLI / env switches must fail loudly.
    for (args, env) in [
        (&["--depth-prepass", "bogus"][..], &[][..]),
        (&["--time-parts", "maybe"][..], &[][..]),
        (&[][..], &[("LUDUS_DEPTH_PREPASS", "bogus")][..]),
        (&[][..], &[("LUDUS_TIME_PARTS", "yes")][..]),
    ] {
        let (st, _) = run_worker_case(&dir, mesh_hash, args, env, None, false);
        assert!(!st.success(), "expected failure for args={args:?} env={env:?}");
    }
}
