//! Stage 1 Track E (Step 1.3) integration tests for `NativeDevice` (F17) and
//! `ludus-worker --backend native|vulkan` (F18):
//! - Real 48-entry AOT archive (`atrium-shader-compile --aot-ludus`) with 0
//!   runtime compiles across all 27 Ludus system shaders (including `depth.cut.frag.spv`)
//!   + pixel/visibility parity against `fresco-3d` CPU oracle and Lavapipe Vulkan
//! - Depth pre-pass (AOT `SystemShaderId(48)`) and custom `STAGE_ASSET`
//!   (`toon.surface.spv`) via one-shot `atrium-shader-compile --stdio`, including
//!   mixed AOT + custom pass under `Readback::Shown` (`Kept::Shown` remap agreement)
//!   and `compare_readbacks` toggling
//! - Chunked large buffer uploads (> 16 MiB), multi-mip textures, texture groups,
//!   cascade `destroy_texture`, row-striped 1080p `ReadColour` (> 16 MiB), and
//!   `ExportShare` `SCM_RIGHTS` descriptor transfer over a Unix socket
//! - GPU timestamp info/calibration, `parts()`/`gpu_parts()`, and resilience
//!   against invalid calls without poisoning the executor session
//! - `ludus-worker` `--backend native|vulkan`, `LUDUS_BACKEND` env fallback,
//!   default remaining `vulkan`, loud failure on invalid values or unreachable
//!   socket, and live `/proc/<pid>/fd` zero `/dev/atrium-gpu*` fd verification
//!
//! Needs `sh ludus-render/shaders/build.sh` first.

#![forbid(unsafe_code)]

mod common;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use aqueduct::{envelope, flag, Header};
use atrium_gpu_native_proto::{ShaderTarget, ShareFormat, ShareTarget};
use fresco_3d::{
    cook_geometry, primary_at, shaded_at, Alpha, Emitter, EmitterParams, Finish, Geometry,
    GeometryAssetParams, GeometryParams, GeometrySurface, InBatch, LightParams, MaterialParams,
    ModelParams, PhysicalCameraParams, PhysicalEnvironmentParams, PhysicalSurfaceParams, Pose,
    PoseParams, Snapshot, Stage, Staged, SunParams, Texture, ACCEPT, BLEND_ADD, BLEND_OVER,
    CAMERA, ENVIRONMENT, FRAME, GEOMETRY_ASSET, HAS_SKIN, HELLO, MATERIAL, MAX_RECORD, MODEL, QUIT,
    SUN,
};
use fresco_protocol::{control, SceneNodeSetPayload, CLASS_DISPLAY};
use ludus_render::device::{
    Blend, BufferUse, Device, Draw, Error, Pass, PipelineDesc, Readback, Rows, ROW_BYTES,
};
use ludus_render::native::{ExecutorSpawnConfig, NativeDevice};
use ludus_render::vulkan::Vulkan;
use ludus_render::{Renderer, ShaderFiles};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ludus-native-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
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

struct TestToolchain {
    executor_bin: PathBuf,
    compiler_bin: PathBuf,
    aot_path: PathBuf,
    _aot_guard: Option<PathBuf>,
}

fn find_or_build_crate_bin(
    env_primary: &str,
    env_alias: &str,
    crate_dir: &str,
    bin_name: &str,
) -> PathBuf {
    for var in [env_primary, env_alias] {
        if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let pb = PathBuf::from(p);
            assert!(
                pb.is_file(),
                "{var} points to missing binary: {}",
                pb.display()
            );
            return pb;
        }
    }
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
    if let Some(candidate) = newest {
        return candidate;
    }
    let status = Command::new("cargo")
        .arg("build")
        .arg("--locked")
        .arg("--release")
        .current_dir(&crate_path)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke cargo build for {crate_dir}: {e}"));
    assert!(
        status.success(),
        "cargo build --locked --release failed in {}",
        crate_path.display()
    );
    let built = crate_path.join("target").join("release").join(bin_name);
    assert!(
        built.is_file(),
        "expected built binary at {}",
        built.display()
    );
    built
}

fn toolchain() -> &'static TestToolchain {
    static TC: OnceLock<TestToolchain> = OnceLock::new();
    TC.get_or_init(|| {
        let executor_bin = find_or_build_crate_bin(
            "LUDUS_NATIVE_GPU_EXEC",
            "ATRIUM_GPU_NATIVE_EXECUTOR",
            "atrium-gpu-native-executor",
            "atrium-gpu-native-executor",
        );
        let compiler_bin = find_or_build_crate_bin(
            "ATRIUM_SHADER_COMPILE_BIN",
            "ATRIUM_SHADER_COMPILE",
            "atrium-shader-compile",
            "atrium-shader-compile",
        );
        for var in ["LUDUS_NATIVE_GPU_AOT", "ATRIUM_GPU_NATIVE_AOT"] {
            if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                let pb = PathBuf::from(p);
                assert!(pb.is_file(), "{var} points to missing AOT archive: {}", pb.display());
                return TestToolchain {
                    executor_bin,
                    compiler_bin,
                    aot_path: pb,
                    _aot_guard: None,
                };
            }
        }
        let aot_dir = std::env::temp_dir().join(format!(
            "ludus-native-aot-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&aot_dir);
        let aot_path = aot_dir.join("ludus-gfx1036.aota");
        let output = Command::new(&compiler_bin)
            .arg("--aot-ludus")
            .arg("--shaders")
            .arg(common::shaders())
            .arg("--out")
            .arg(&aot_path)
            .arg("--target")
            .arg("gfx1036")
            .output()
            .expect("invoke atrium-shader-compile --aot-ludus");
        assert!(
            output.status.success(),
            "atrium-shader-compile --aot-ludus failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        TestToolchain {
            executor_bin,
            compiler_bin,
            aot_path,
            _aot_guard: Some(aot_dir),
        }
    })
}

fn is_software_adapter_name(name: &str) -> bool {
    let lo = name.to_ascii_lowercase();
    ["llvmpipe", "lavapipe", "software", "swiftshader", "cpu"]
        .iter()
        .any(|tok| lo.contains(tok))
}

fn require_hw_socket() -> Option<PathBuf> {
    let req = std::env::var("LUDUS_NATIVE_REQUIRE_HW")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    if !req {
        return None;
    }
    let sock = std::env::var_os("LUDUS_NATIVE_GPU_SOCK")
        .or_else(|| std::env::var_os("LUDUS_NATIVE_SOCKET"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .expect("LUDUS_NATIVE_REQUIRE_HW=1 requires LUDUS_NATIVE_GPU_SOCK to be set");
    Some(sock)
}

fn hw_compiler_bin() -> Option<PathBuf> {
    let has_key = std::env::var_os("ATRIUM_SHADER_ATTEST_KEY_FILE")
        .or_else(|| std::env::var_os("ATRIUM_SHADER_ATTEST_KEY_FD"))
        .is_some_and(|v| !v.is_empty());
    if !has_key {
        // Live broker door (`LUDUS_NATIVE_GPU_SOCK` without local key file): let
        // `NativeDevice` route `ASCC` compiles through the broker door so
        // `org.atrium.shader-compile` signs them with the broker's per-boot HMAC key.
        return None;
    }
    for var in ["ATRIUM_SHADER_COMPILE_BIN", "ATRIUM_SHADER_COMPILE"] {
        if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let pb = PathBuf::from(p);
            assert!(
                pb.is_file(),
                "{var} points to missing compiler binary: {}",
                pb.display()
            );
            return Some(pb);
        }
    }
    Some(toolchain().compiler_bin.clone())
}

fn spawn_native_device(w: u32, h: u32) -> NativeDevice {
    if let Some(sock) = require_hw_socket() {
        let dev = NativeDevice::connect_socket_with_compiler(
            &sock,
            hw_compiler_bin(),
            w,
            h,
        )
        .unwrap_or_else(|e| {
            panic!(
                "connect hardware native executor at {} failed: {e}",
                sock.display()
            )
        });
        assert!(
            !is_software_adapter_name(&dev.name()),
            "LUDUS_NATIVE_REQUIRE_HW=1 refused software/CPU native adapter {:?}",
            dev.name()
        );
        return dev;
    }
    let tc = toolchain();
    NativeDevice::spawn_executor(
        w,
        h,
        ExecutorSpawnConfig {
            executor_bin: Some(tc.executor_bin.clone()),
            compiler_bin: Some(tc.compiler_bin.clone()),
            aot_path: Some(tc.aot_path.clone()),
            target: Some(ShaderTarget::Gfx1036),
            cache_dir: None,
        },
    )
    .expect("spawn NativeDevice")
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_listening_executor(sock_path: &Path) -> ChildGuard {
    let tc = toolchain();
    let _ = std::fs::remove_file(sock_path);
    let child = Command::new(&tc.executor_bin)
        .arg("--backend")
        .arg("cpu")
        .arg("--listen")
        .arg(sock_path)
        .arg("--aot")
        .arg(&tc.aot_path)
        .arg("--target")
        .arg("gfx1036")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn listening atrium-gpu-native-executor");
    let guard = ChildGuard(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock_path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for executor socket {}",
            sock_path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    guard
}

fn spirv(name: &str) -> Vec<u32> {
    let path = common::shaders().join(format!("{name}.spv"));
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; run `sh ludus-render/shaders/build.sh`", path.display()));
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&w| u32::from_le_bytes(w))
        .collect()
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
    SunParams {
        direction: direction.map(|x| x / len),
        irradiance: [3.0, 2.8, 2.4],
    }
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
        declared: GeometryParams {
            vertices: 4,
            triangles: 2,
            streams: 0,
        },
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
        declared: GeometryParams {
            vertices: 4,
            triangles: 2,
            streams: HAS_SKIN,
        },
        asset: None,
        positions: vec![
            [-0.4, -0.4, 0.],
            [0.4, -0.4, 0.],
            [0.4, 0.4, 0.],
            [-0.4, 0.4, 0.],
        ],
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
    Arc::new(Texture {
        width: 32,
        height: 32,
        rgba,
        asset: [if cutout { 2 } else { 1 }; 32],
    })
}

fn flat_normal_texture() -> Arc<Texture> {
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..(16 * 16) {
        rgba.extend_from_slice(&[128, 128, 255, 255]);
    }
    Arc::new(Texture {
        width: 16,
        height: 16,
        rgba,
        asset: [3; 32],
    })
}

fn placed(geometry: &Arc<Geometry>, reflectance: [f32; 3], rows: [[f32; 4]; 3]) -> GeometrySurface {
    GeometrySurface {
        geometry: geometry.clone(),
        surface: PhysicalSurfaceParams {
            mesh: 0,
            reflectance,
        },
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

fn aot_system_scene(batch_x_shift: f32, joint_y_shift: f32) -> Snapshot {
    let quad = card();
    let arm = skinned_card();
    let solid_tex = checker_texture(false);
    let cut_tex = checker_texture(true);
    let norm_tex = flat_normal_texture();

    let mut geometry = vec![placed(&quad, [0.55, 0.5, 0.45], at(0.0, 0.0, -1.2, 1.5))];

    let mut tex_solid = placed(&quad, [0.9, 0.9, 0.9], at(-0.55, 0.1, -0.5, 0.55));
    tex_solid.texture = Some(solid_tex);
    let mut fin_solid = finish(0.2, 0.45);
    fin_solid.normal = Some(norm_tex);
    tex_solid.finish = Some(fin_solid);
    geometry.push(tex_solid);

    let mut bare_fin = placed(&quad, [0.3, 0.7, 0.4], at(0.55, 0.15, -0.45, 0.45));
    bare_fin.finish = Some(finish(0.7, 0.3));
    geometry.push(bare_fin);

    let mut cutout_surf = placed(&quad, [1.0, 0.9, 0.85], at(0.0, 0.05, 0.1, 0.5));
    cutout_surf.texture = Some(cut_tex);
    let mut cut_fin = finish(0.0, 0.6);
    cut_fin.alpha = Alpha::Cut(0.5);
    cutout_surf.finish = Some(cut_fin);
    geometry.push(cutout_surf);

    for i in 0..2u32 {
        let x = if i == 0 { -0.65 } else { 0.65 } + batch_x_shift;
        let z = 0.25 + 0.1 * i as f32;
        let mut inst = placed(&quad, [0.85, 0.5, 0.2], at(x, -0.45, z, 0.2));
        inst.batch = Some(InBatch {
            node: 90,
            row: i,
            base: [0.85, 0.5, 0.2],
            tint: if i == 0 {
                [255, 220, 180, 255]
            } else {
                [180, 230, 255, 255]
            },
        });
        geometry.push(inst);
    }

    let pose = Arc::new(Pose {
        declared: PoseParams { joints: 2 },
        joints: vec![
            [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
            [
                [1., 0., 0., 0.1],
                [0., 1., 0., joint_y_shift],
                [0., 0., 1., 0.05],
            ],
        ],
    });
    let mut skinned = placed(&arm, [0.8, 0.25, 0.5], at(-0.15, 0.4, 0.3, 0.6));
    skinned.pose = Some((91, pose));
    geometry.push(skinned);

    let mut sheer_surf = placed(&quad, [0.2, 0.6, 0.95], at(0.15, -0.1, 0.55, 0.4));
    let mut sheer_fin = finish(0.0, 0.4);
    sheer_fin.opacity = 0.45;
    sheer_fin.alpha = Alpha::Blended;
    sheer_surf.finish = Some(sheer_fin);
    geometry.push(sheer_surf);

    let dir = [0.0f32, -0.3, -0.95];
    let dlen = dir.iter().map(|x| x * x).sum::<f32>().sqrt();
    Snapshot {
        surfaces: Vec::new(),
        geometry,
        camera: camera(),
        environment: PhysicalEnvironmentParams {
            radiance: [0.25, 0.28, 0.32],
        },
        sun: Some(sun([0.35, 0.7, 0.6])),
        emitters: vec![
            Emitter {
                node: 200,
                texture: None,
                params: EmitterParams {
                    origin: [-0.3, 0.35, 0.7],
                    age: 0.5,
                    rate: 20.0,
                    lifetime: 1.2,
                    direction: [0.0, 1.0, 0.0],
                    spread: 0.15,
                    speed: [0.5, 0.9],
                    gravity: [0.0, -0.4, 0.0],
                    size: [0.12, 0.04],
                    colour: [[1.0, 0.7, 0.3, 0.85], [0.8, 0.2, 0.1, 0.0]],
                    texture: 0,
                    blend: BLEND_ADD,
                    soft: true,
                    seed: 7,
                    ceiling: 32,
                },
            },
            Emitter {
                node: 201,
                texture: None,
                params: EmitterParams {
                    origin: [0.35, 0.35, 0.75],
                    age: 0.4,
                    rate: 18.0,
                    lifetime: 1.0,
                    direction: [0.0, 1.0, 0.0],
                    spread: 0.12,
                    speed: [0.4, 0.8],
                    gravity: [0.0, -0.2, 0.0],
                    size: [0.14, 0.05],
                    colour: [[0.35, 0.75, 1.0, 0.65], [0.2, 0.4, 0.9, 0.0]],
                    texture: 0,
                    blend: BLEND_OVER,
                    soft: false,
                    seed: 13,
                    ceiling: 32,
                },
            },
        ],
        lights: vec![LightParams {
            position: [0.0, 0.8, 1.5],
            power: [18.0, 16.0, 14.0],
            range: 6.0,
            spot: 1,
            direction: dir.map(|x| x / dlen),
            cone: [0.3, 0.65],
            shadow: 1,
        }],
    }
}

fn oracle_simple_scene() -> Snapshot {
    let quad = card();
    Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            placed(&quad, [0.6, 0.45, 0.35], at(0.0, 0.0, -1.0, 1.4)),
            placed(&quad, [0.25, 0.65, 0.85], at(0.25, 0.1, -0.1, 0.5)),
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams {
            radiance: [0.22, 0.25, 0.30],
        },
        sun: Some(sun([0.35, 0.75, 0.55])),
        emitters: Vec::new(),
        lights: Vec::new(),
    }
}

fn compare_frames(
    colour_a: &[[f32; 4]],
    vis_a: &[Option<(u32, f32)>],
    colour_b: &[[f32; 4]],
    vis_b: &[Option<(u32, f32)>],
) -> (usize, f32, usize) {
    assert_eq!(colour_a.len(), colour_b.len());
    assert_eq!(vis_a.len(), vis_b.len());
    let mut vis_diff = 0usize;
    let mut max_err = 0.0f32;
    let mut big_err = 0usize;
    for i in 0..colour_a.len() {
        let same_vis = match (vis_a[i], vis_b[i]) {
            (None, None) => true,
            (Some((sa, da)), Some((sb, db))) => sa == sb && (da - db).abs() <= 1e-3 * db.abs().max(1.0),
            _ => false,
        };
        if !same_vis {
            vis_diff += 1;
            continue;
        }
        for c in 0..3 {
            let err = (colour_a[i][c] - colour_b[i][c]).abs();
            if err > max_err {
                max_err = err;
            }
            let scale = colour_a[i][c].abs().max(colour_b[i][c].abs()).max(1.0);
            if err > 0.03 * scale {
                big_err += 1;
            }
        }
    }
    (vis_diff, max_err, big_err)
}

#[test]
fn native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle() {
    let _alone = common::alone();
    const W: u32 = 256;
    const H: u32 = 144;
    let files = ShaderFiles::read(&common::shaders())
        .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
    let shaders = files.shaders();

    // 1. Full feature scene through AOT archive: assert 0 runtime compiles!
    let native_dev = spawn_native_device(W, H);
    eprintln!("native-adapter: {}", native_dev.name());
    let mut native_r = Renderer::new(native_dev, &shaders, 512).unwrap();

    let scene1 = aot_system_scene(0.0, 0.05);
    let f1 = native_r.render(&scene1).unwrap();
    assert_eq!(f1.colour.len(), (W * H) as usize);

    // Rewrite rows and skin pose in place on frame 2.
    let scene2 = aot_system_scene(0.15, 0.15);
    let f2 = native_r.render(&scene2).unwrap();
    assert_eq!(f2.colour.len(), (W * H) as usize);
    assert_ne!(
        f1.colour, f2.colour,
        "rows/skin rewrite must produce visible frame change"
    );

    // Also render in Readback::Shown (both with show pass and without show pass) using AOT!
    native_r.set_readback(Readback::Shown);
    let f_shown_with_show = native_r.render(&scene1).unwrap();
    assert_eq!(f_shown_with_show.shown.len(), (W * H * 4) as usize);

    let simple = oracle_simple_scene();
    let f_shown_lean = native_r.render(&simple).unwrap();
    assert_eq!(f_shown_lean.shown.len(), (W * H * 4) as usize);

    // Critical invariant: 0 runtime compiles across all 26 system shaders & all 3 Kept modes!
    assert_eq!(
        native_r.device().runtime_compiles(),
        0,
        "system shaders must resolve 100% from AOT archive with 0 runtime compiles"
    );
    assert!(
        native_r.device().aot_hits() > 0,
        "expected non-zero AOT hits"
    );

    // 2. Compare simple sunlit shadow scene against fresco-3d CPU oracle AND Vulkan.
    native_r.set_readback(Readback::Check);
    let native_simple = native_r.render(&simple).unwrap();
    // Release the native GPU session before opening Vulkan on single-owner hardware queues.
    drop(native_r);

    let oracle_vis = primary_at(&simple, W as usize, H as usize).unwrap();
    let oracle_col = shaded_at(&simple, W as usize, H as usize).unwrap();
    let mut vis_mismatch = 0usize;
    let mut col_mismatch = 0usize;
    let mut compared = 0usize;
    for i in 0..(W * H) as usize {
        let same_vis = match (native_simple.visibility[i], oracle_vis[i]) {
            (None, None) => true,
            (Some((sa, da)), Some((sb, db))) => sa == sb && (da - db).abs() <= 1e-3 * db.abs().max(1.0),
            _ => false,
        };
        if !same_vis {
            vis_mismatch += 1;
            continue;
        }
        compared += 1;
        for c in 0..3 {
            let a = native_simple.colour[i][c];
            let b = oracle_col[i][c];
            let scale = a.abs().max(b.abs()).max(1.0);
            if (a - b).abs() > 0.025 * scale {
                col_mismatch += 1;
                break;
            }
        }
    }
    let vis_rate = vis_mismatch as f64 / (W * H) as f64;
    let col_rate = col_mismatch as f64 / compared.max(1) as f64;
    assert!(
        vis_rate <= 0.005,
        "native vs fresco-3d oracle visibility mismatch rate {vis_rate:.5} ({vis_mismatch} px)"
    );
    assert!(
        col_rate <= 0.01,
        "native vs fresco-3d oracle lighting mismatch rate {col_rate:.5} ({col_mismatch}/{compared} px)"
    );

    // Compare against Lavapipe Vulkan (fails loudly if no Vulkan adapter / broken ICD).
    let vk_dev = Vulkan::new(W, H).expect("a Vulkan adapter");
    let mut vk_r = Renderer::new(vk_dev, &shaders, 512).unwrap();
    let vk_simple = vk_r.render(&simple).unwrap();
    let (vis_diff, _max_err, big_err) = compare_frames(
        &native_simple.colour,
        &native_simple.visibility,
        &vk_simple.colour,
        &vk_simple.visibility,
    );
    let vk_vis_rate = vis_diff as f64 / (W * H) as f64;
    let vk_col_rate = big_err as f64 / (W * H * 3) as f64;
    assert!(
        vk_vis_rate <= 0.005,
        "native vs Vulkan visibility mismatch {vk_vis_rate:.5}"
    );
    assert!(
        vk_col_rate <= 0.01,
        "native vs Vulkan colour mismatch {vk_col_rate:.5}"
    );
}

#[test]
fn native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler() {
    let _alone = common::alone();
    const W: u32 = 256;
    const H: u32 = 144;
    let files = ShaderFiles::read(&common::shaders())
        .unwrap_or_else(|e| panic!("{e}; run `sh ludus-render/shaders/build.sh`"));
    let shaders = files.shaders();

    let quad = card();
    let arm = skinned_card();
    let cut_tex = checker_texture(true);
    let toon_bytes = std::fs::read(common::shaders().join("toon.surface.spv"))
        .expect("toon.surface.spv must be built by shaders/build.sh");
    let toon_stage = Arc::new(Stage::from_bytes(&toon_bytes, [0x77; 32]).unwrap());

    let mut cut_alone = placed(&quad, [0.95, 0.85, 0.75], at(-0.4, 0.0, 0.1, 0.45));
    cut_alone.texture = Some(cut_tex.clone());
    let mut cut_fin = finish(0.0, 0.5);
    cut_fin.alpha = Alpha::Cut(0.5);
    cut_alone.finish = Some(cut_fin.clone());

    let mut cut_rows = placed(&quad, [0.85, 0.9, 0.7], at(0.5, -0.35, 0.15, 0.25));
    cut_rows.texture = Some(cut_tex.clone());
    cut_rows.finish = Some(cut_fin.clone());
    cut_rows.batch = Some(InBatch {
        node: 92,
        row: 0,
        base: [0.85, 0.9, 0.7],
        tint: [255, 255, 255, 255],
    });

    let pose = Arc::new(Pose {
        declared: PoseParams { joints: 2 },
        joints: vec![
            [[1., 0., 0., 0.], [0., 1., 0., 0.], [0., 0., 1., 0.]],
            [[1., 0., 0., 0.05], [0., 1., 0., 0.05], [0., 0., 1., 0.]],
        ],
    });
    let mut cut_skin = placed(&arm, [0.7, 0.85, 0.9], at(0.5, 0.35, 0.2, 0.4));
    cut_skin.texture = Some(cut_tex);
    cut_skin.finish = Some(cut_fin);
    cut_skin.pose = Some((93, pose));

    // Custom STAGE_ASSET mixed in the same pass as system AOT shaders!
    let mut toon_surf = placed(&quad, [0.9, 0.35, 0.2], at(0.0, 0.0, 0.3, 0.45));
    toon_surf.stage = Some(Staged {
        stage: toon_stage,
        own: [3.0, 0.2, 0.9, 1.0, 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0.],
    });

    let scene = Snapshot {
        surfaces: Vec::new(),
        geometry: vec![
            placed(&quad, [0.4, 0.4, 0.45], at(0.0, 0.0, -1.1, 1.5)),
            cut_alone,
            cut_rows,
            cut_skin,
            toon_surf,
        ],
        camera: camera(),
        environment: PhysicalEnvironmentParams {
            radiance: [0.25, 0.28, 0.3],
        },
        sun: Some(sun([0.4, 0.7, 0.6])),
        emitters: Vec::new(),
        lights: Vec::new(),
    };

    // Baseline without depth pre-pass.
    let mut r_off = Renderer::new(spawn_native_device(W, H), &shaders, 512).unwrap();
    r_off.set_depth_prepass(false);
    let f_off = r_off.render(&scene).unwrap();
    // Only toon.surface.spv compiled (for Kept::All) — 1 compile.
    assert_eq!(
        r_off.device().runtime_compiles(),
        1,
        "expected exactly 1 runtime compile for toon.surface.spv under Kept::All"
    );
    drop(r_off);

    // With depth pre-pass across alone + rows + skin cut-out + toon.surface.spv.
    let mut r_on = Renderer::new(spawn_native_device(W, H), &shaders, 512).unwrap();
    r_on.set_depth_prepass(true);
    let f_on = r_on.render(&scene).unwrap();
    // depth.cut.frag.spv resolves from the 48-entry AOT archive (SystemShaderId(48))
    // with 0 runtime compiles across alone/rows/skin; only custom toon.surface.spv compiles once!
    assert_eq!(
        r_on.device().runtime_compiles(),
        1,
        "expected 0 runtime compiles for AOT depth.cut.frag.spv and 1 for custom toon.surface.spv"
    );

    let (vis_diff, max_err, _) = compare_frames(
        &f_off.colour,
        &f_off.visibility,
        &f_on.colour,
        &f_on.visibility,
    );
    assert_eq!(vis_diff, 0, "depth pre-pass A/B visibility mismatch");
    assert!(
        max_err <= 1e-4,
        "depth pre-pass A/B colour mismatch: max_err={max_err}"
    );

    // Verify toon surface (index 4 in geometry) actually rendered non-background pixels.
    let toon_hit_pixels = f_on
        .visibility
        .iter()
        .filter(|v| matches!(v, Some((4, _))))
        .count();
    assert!(
        toon_hit_pixels > 50,
        "toon surface did not render ({toon_hit_pixels} px)"
    );

    // Critical M4 Note #2 test: mix system AOT + custom toon.surface.spv under Readback::Shown
    // (Kept::Shown). Both MUST agree on mrt_remap = [0xff, 0, 0xff, 0xff]!
    r_on.set_readback(Readback::Shown);
    let f_shown = r_on.render(&scene).unwrap();
    assert_eq!(f_shown.shown.len(), (W * H * 4) as usize);
    let mut expected_shown = Vec::new();
    ludus_render::display::encode(&f_on.colour, &mut expected_shown).unwrap();
    let max_byte_delta = f_shown
        .shown
        .iter()
        .zip(&expected_shown)
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_byte_delta <= 1,
        "Readback::Shown mixed AOT + custom stage mismatch: max_byte_delta={max_byte_delta}"
    );

    // Toggle Readback::Check <-> Readback::Shown via compare_readbacks on the same Renderer.
    r_on.compare_readbacks(2);
    for _ in 0..6 {
        let f = r_on.render(&scene).unwrap();
        assert!(!f.colour.is_empty() || !f.shown.is_empty());
    }
    assert!(
        r_on.compared().is_some(),
        "compare_readbacks should record both Check and Shown timings"
    );
}

#[test]
fn native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket() {
    let _alone = common::alone();
    let _dir_guard;
    let _server;
    let hw_mode = require_hw_socket().is_some();
    let (sock_path, compiler_opt) = if let Some(hw_sock) = require_hw_socket() {
        _dir_guard = None;
        _server = None;
        (hw_sock, hw_compiler_bin())
    } else {
        let tc = toolchain();
        let dir = TempDir::new("unix-sock");
        let p = dir.0.join("exec.sock");
        let srv = spawn_listening_executor(&p);
        _dir_guard = Some(dir);
        _server = Some(srv);
        (p, Some(tc.compiler_bin.clone()))
    };

    // 1. 1920x1080 RGBA32F is 33,177,600 bytes (> 16 MiB MAX_FRAME_BYTES), forcing row-striped ReadColour!
    const W: u32 = 1920;
    const H: u32 = 1080;
    let mut dev = NativeDevice::connect_socket_with_compiler(
        &sock_path,
        compiler_opt,
        W,
        H,
    )
    .expect("connect_socket to listening executor");
    if hw_mode {
        assert!(
            !is_software_adapter_name(&dev.name()),
            "LUDUS_NATIVE_REQUIRE_HW=1 refused software/CPU adapter {:?}",
            dev.name()
        );
    }

    // Chunked > 16 MiB buffer upload.
    let big_len = 17 * 1024 * 1024;
    let big_bytes = vec![0x5Au8; big_len];
    let big_buf = dev
        .create_buffer(BufferUse::Vertex, &big_bytes)
        .expect("chunked >16 MiB CreateBuffer + WriteBuffer");
    dev.destroy_buffer(big_buf);
    // Unknown & duplicate destroys must be silently ignored without poisoning the session.
    dev.destroy_buffer(big_buf);
    dev.destroy_buffer(ludus_render::device::BufferId(999_999));

    // Multi-mip texture + plain texture + texture group + cascade destroy.
    let mip0 = vec![200u8; 4 * 4 * 4];
    let mip1 = vec![150u8; 2 * 2 * 4];
    let mip2 = vec![100u8; 4];
    let base_tex = dev
        .create_texture_levels(false, &[(4, 4, &mip0), (2, 2, &mip1), (1, 1, &mip2)])
        .expect("multi-mip create_texture_levels");
    let plain_tex = dev
        .create_texture_plain(2, 2, &[128u8; 16])
        .expect("create_texture_plain");
    let grp = dev
        .create_texture_group([Some(base_tex), Some(plain_tex), None, None, None])
        .expect("create_texture_group");
    // Destroying member cascades group destruction; destroying grp afterward must be ignored locally!
    dev.destroy_texture(base_tex);
    dev.destroy_texture(grp);
    dev.destroy_texture(ludus_render::device::TextureId(888_888));
    dev.destroy_texture(plain_tex);

    // Render one 1080p frame to exercise multi-stripe ReadColour + ExportShare(Colour & Shown).
    let scene_vs = spirv("scene.vert");
    let scene_fs = spirv("scene.frag");
    let shadow_vs = spirv("shadow.vert");
    let scene_pipe = dev
        .create_pipeline(&PipelineDesc {
            vertex: &scene_vs,
            fragment: Some(&scene_fs),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
            draw_constants: 128,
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
    let shadow_pipe = dev
        .create_pipeline(&PipelineDesc {
            vertex: &shadow_vs,
            fragment: None,
            vertex_stride: 32,
            uv_offset: None,
            normal_offset: None,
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
    let shadow_target = dev.create_shadow_target(64).unwrap();
    dev.render(&Pass {
        pipeline: shadow_pipe,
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

    let clear = [0.25, 0.5, 0.75, 1.0];
    dev.render(&Pass {
        pipeline: scene_pipe,
        shadow: shadow_target,
        clear,
        frame_constants: &[0u8; 128],
        draws: &[],
        show: None,
        lights: None,
        far_shadows: [None; 2],
        depth_prepass: &[],
    })
    .unwrap();

    // Multi-stripe 1080p ReadColour.
    let colour = dev.read_colour().expect("striped 1080p read_colour");
    assert_eq!(colour.len(), (W * H) as usize);
    assert_eq!(colour[0], clear);
    assert_eq!(colour[colour.len() - 1], clear);

    // ExportShare(Colour) over SCM_RIGHTS: verify byte-exact equality with read_colour.
    let exported_col = dev
        .export_share(ShareTarget::Colour)
        .expect("export_share Colour");
    assert_eq!(exported_col.width, W);
    assert_eq!(exported_col.height, H);
    assert_eq!(exported_col.format, ShareFormat::Rgba32F);
    assert_eq!(exported_col.stride_bytes, W * 16);
    assert_eq!(exported_col.size_bytes, u64::from(W) * u64::from(H) * 16);
    assert!(exported_col.fd.is_some(), "expected SCM_RIGHTS fd for Colour");
    let first_px_bytes = exported_col
        .read_bytes(16)
        .expect("mmap read ExportShare(Colour)");
    let first_px = [
        f32::from_le_bytes(first_px_bytes[0..4].try_into().unwrap()),
        f32::from_le_bytes(first_px_bytes[4..8].try_into().unwrap()),
        f32::from_le_bytes(first_px_bytes[8..12].try_into().unwrap()),
        f32::from_le_bytes(first_px_bytes[12..16].try_into().unwrap()),
    ];
    assert_eq!(first_px, colour[0]);

    // Switch to Readback::Shown, render, compare read_shown vs ExportShare(Shown).
    dev.set_readback(Readback::Shown);
    dev.render(&Pass {
        pipeline: scene_pipe,
        shadow: shadow_target,
        clear,
        frame_constants: &[0u8; 128],
        draws: &[],
        show: None,
        lights: None,
        far_shadows: [None; 2],
        depth_prepass: &[],
    })
    .unwrap();
    let mut shown = Vec::new();
    dev.read_shown(&mut shown).expect("read_shown");
    assert_eq!(shown.len(), (W * H * 4) as usize);

    let exported_shown = dev
        .export_share(ShareTarget::Shown)
        .expect("export_share Shown");
    assert_eq!(exported_shown.format, ShareFormat::Rgba8Unorm);
    assert_eq!(exported_shown.stride_bytes, W * 4);
    assert!(
        exported_shown.fd.is_some(),
        "expected SCM_RIGHTS fd for Shown"
    );
    let fd_bytes = exported_shown
        .read_bytes(shown.len())
        .expect("mmap read ExportShare(Shown)");
    assert_eq!(
        fd_bytes, shown,
        "ExportShare(Shown) fd bytes must match read_shown exactly"
    );
}

#[test]
fn native_timing_calibration_and_invalid_call_resilience() {
    let _alone = common::alone();
    let mut dev = spawn_native_device(128, 128);

    // Pre-render readbacks must fail locally without poisoning session.
    assert!(matches!(dev.read_colour(), Err(Error::Invalid(_))));
    assert!(matches!(dev.read_visibility(), Err(Error::Invalid(_))));
    let mut tmp_shown = Vec::new();
    assert!(matches!(dev.read_shown(&mut tmp_shown), Err(Error::Invalid(_))));

    // Calibrate timestamps BEFORE enabling time_parts: must not pollute parts().
    let ts_info = dev.gpu_timestamp_info();
    assert!(ts_info.is_some(), "CPU executor exposes timestamp info");
    let cal = dev.calibrate_gpu_timestamps().unwrap();
    assert!(cal.and_then(|c| c.calibration_ratio).is_some());
    assert!(dev.parts().is_none(), "parts() must remain None until time_parts()");

    let scene_vs = spirv("scene.vert");
    let scene_fs = spirv("scene.frag");
    let shadow_vs = spirv("shadow.vert");

    // Invalid PipelineDesc combinations must return Err(Error::Invalid(_)) without killing session.
    assert!(matches!(
        dev.create_pipeline(&PipelineDesc {
            vertex: &shadow_vs,
            fragment: None,
            vertex_stride: 32,
            uv_offset: None,
            normal_offset: None,
            draw_constants: 64,
            rows: false,
            skin: None,
            blend: Some(Blend::Add),
            show: false,
            own: false,
            finish: false,
            cut: false,
            depth_only: false,
            depth_equal: false,
        }),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        dev.create_pipeline(&PipelineDesc {
            vertex: &scene_vs,
            fragment: Some(&scene_fs),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
            draw_constants: 128,
            rows: false,
            skin: None,
            blend: None,
            show: false,
            own: false,
            finish: false,
            cut: false,
            depth_only: true,
            depth_equal: true,
        }),
        Err(Error::Invalid(_))
    ));

    // Invalid buffer creation / write_buffer must return Err(Error::Invalid(_)) without poisoning.
    assert!(matches!(dev.create_buffer(BufferUse::Vertex, &[]), Err(Error::Invalid(_))));
    assert!(matches!(
        dev.create_buffer(BufferUse::Own, &[0u8; 32]),
        Err(Error::Invalid(_))
    ));
    let vbuf = dev.create_buffer(BufferUse::Vertex, &[0u8; 64]).unwrap();
    assert!(matches!(
        dev.write_buffer(vbuf, 0, &[1u8; 4]),
        Err(Error::Invalid(_))
    ));
    let rbuf = dev
        .create_buffer(BufferUse::Rows, &vec![0u8; ROW_BYTES as usize])
        .unwrap();
    assert!(matches!(
        dev.write_buffer(rbuf, ROW_BYTES as u64, &[1u8; 4]),
        Err(Error::Invalid(_))
    ));

    // Now verify the SAME NativeDevice still works cleanly with timing enabled!
    dev.time_parts();
    let shadow_pipe = dev
        .create_pipeline(&PipelineDesc {
            vertex: &shadow_vs,
            fragment: None,
            vertex_stride: 32,
            uv_offset: None,
            normal_offset: None,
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
    let scene_pipe = dev
        .create_pipeline(&PipelineDesc {
            vertex: &scene_vs,
            fragment: Some(&scene_fs),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
            draw_constants: 128,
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
    let target = dev.create_shadow_target(64).unwrap();

    // Sampling an undrawn shadow target must fail locally without poisoning session.
    assert!(matches!(
        dev.render(&Pass {
            pipeline: scene_pipe,
            shadow: target,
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

    // Invalid pass with non-finite clear or bad draw rows must fail locally.
    let ibuf = dev.create_buffer(BufferUse::Index, &[0u8; 12]).unwrap();
    assert!(matches!(
        dev.render(&Pass {
            pipeline: shadow_pipe,
            shadow: target,
            clear: [f32::NAN, 0., 0., 1.],
            frame_constants: &[],
            draws: &[Draw {
                vertices: vbuf,
                indices: ibuf,
                index_count: 3,
                constants: vec![0u8; 64],
                texture: None,
                pipeline: None,
                rows: Some(Rows {
                    buffer: rbuf,
                    first: 0,
                    count: 1,
                }),
                joints: None,
                own: None,
            }],
            show: None,
            lights: None,
            far_shadows: [None; 2],
            depth_prepass: &[],
        }),
        Err(Error::Invalid(_))
    ));

    // Real make_ready + shadow + scene + readback on the exact same session!
    dev.make_ready(&[shadow_pipe, scene_pipe], false).unwrap();
    assert!(dev.pipelines_made() >= 2);
    dev.render(&Pass {
        pipeline: shadow_pipe,
        shadow: target,
        clear: [0.; 4],
        frame_constants: &[],
        draws: &[],
        show: None,
        lights: None,
        far_shadows: [None; 2],
        depth_prepass: &[],
    })
    .unwrap();
    dev.render(&Pass {
        pipeline: scene_pipe,
        shadow: target,
        clear: [0.1, 0.2, 0.3, 1.0],
        frame_constants: &[0u8; 128],
        draws: &[],
        show: None,
        lights: None,
        far_shadows: [None; 2],
        depth_prepass: &[],
    })
    .unwrap();
    assert!(dev.last_scene().is_some());
    let parts = dev.parts().expect("parts() populated after render");
    assert_eq!(parts[0].0, 1, "1 shadow pass timed");
    assert_eq!(parts[1].0, 1, "1 scene pass timed");
    let gpu_parts = dev.gpu_parts().expect("gpu_parts() populated");
    assert_eq!(gpu_parts.shadow.0, 1);
    assert_eq!(gpu_parts.scene_colour.0, 1);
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

#[cfg(target_os = "linux")]
fn inspect_live_worker_fds(pid: u32) -> (usize, usize) {
    let fd_dir = format!("/proc/{pid}/fd");
    let entries = std::fs::read_dir(&fd_dir)
        .unwrap_or_else(|e| panic!("failed to inspect live worker fd table {fd_dir}: {e}"));
    let mut total = 0usize;
    let mut gpu = 0usize;
    for entry in entries.flatten() {
        total += 1;
        if let Ok(target) = std::fs::read_link(entry.path()) {
            if target.to_string_lossy().contains("atrium-gpu") {
                gpu += 1;
            }
        }
    }
    (total, gpu)
}

fn drive_worker(
    assets: &TempDir,
    mesh_hash: [u8; 32],
    extra_args: &[&str],
    extra_env: &[(&str, &str)],
    dump: Option<&Path>,
    expect_ok: bool,
) -> (std::process::ExitStatus, String, usize) {
    let (mut app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ludus-worker"));
    cmd.args([
        "--token",
        "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        "--generation",
        "1",
        "--scene-limit",
        "1048576",
        "--extent",
        "160x90",
        "--shadow-side",
        "256",
    ])
    .arg("--shaders")
    .arg(common::shaders())
    .arg("--assets")
    .arg(&assets.0)
    .args(extra_args)
    .env_remove("LUDUS_BACKEND")
    .env_remove("LUDUS_NATIVE_GPU_SOCK")
    .env_remove("LUDUS_NATIVE_SOCKET")
    .env_remove("LUDUS_NATIVE_GPU_EXEC")
    .env_remove("ATRIUM_GPU_NATIVE_EXECUTOR")
    .env_remove("LUDUS_NATIVE_GPU_AOT")
    .env_remove("ATRIUM_GPU_NATIVE_AOT")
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
    let pid = child.id();
    drop(cmd);

    let mut gpu_fds_seen = 0usize;
    if expect_ok {
        wire_ask(&mut app, HELLO, &[]);
        let (_, handle) = wire_reply(&mut app, HELLO);
        wire_set(&mut app, 1, CAMERA, camera());
        wire_set(
            &mut app,
            2,
            ENVIRONMENT,
            PhysicalEnvironmentParams {
                radiance: [0.25, 0.3, 0.35],
            },
        );
        wire_set(&mut app, 3, SUN, sun([0.4, 0.7, 0.6]));
        wire_set(&mut app, 4, GEOMETRY_ASSET, GeometryAssetParams { hash: mesh_hash });
        wire_set(
            &mut app,
            5,
            MATERIAL,
            MaterialParams {
                base_colour: [0.8, 0.3, 0.2],
                base_colour_texture: 0,
            },
        );
        wire_set(
            &mut app,
            6,
            MODEL,
            ModelParams {
                geometry: 4,
                material: 5,
                world_from_mesh: [[1.2, 0., 0., 0.], [0., 1.0, 0., 0.], [0., 0., 1., -0.8]],
            },
        );

        for f in 0u64..2 {
            let mut payload = handle.clone();
            payload.extend_from_slice(&f.to_le_bytes());
            wire_ask(&mut app, ACCEPT, &payload);
            let (flags, _) = wire_reply(&mut app, ACCEPT);
            assert_eq!(flags, flag::IS_RESPONSE);
            #[cfg(target_os = "linux")]
            {
                let (tot_fds, gpu_fds) = inspect_live_worker_fds(pid);
                assert!(
                    tot_fds >= 3,
                    "expected live ludus-worker to hold >=3 fds, saw {tot_fds}"
                );
                gpu_fds_seen = gpu_fds_seen.max(gpu_fds);
            }
        }
        wire_ask(&mut app, QUIT, &[]);
        let (flags, _) = wire_reply(&mut app, QUIT);
        assert_eq!(flags, flag::IS_RESPONSE);
    } else {
        drop(app);
    }

    let out = child.wait_with_output().unwrap();
    (
        out.status,
        String::from_utf8_lossy(&out.stderr).into_owned(),
        gpu_fds_seen,
    )
}

#[test]
fn ludus_worker_backend_cli_and_env_selection_and_zero_gpu_fds() {
    let _alone = common::alone();
    let dir = TempDir::new("worker-backend");
    let positions = [[-1., -1., 0.], [1., -1., 0.], [1., 1., 0.], [-1., 1., 0.]];
    let uvs = [[0., 1.], [1., 1.], [1., 0.], [0., 0.]];
    let mesh_hash = dir.put(
        &cook_geometry(&positions, &[[0, 1, 2], [0, 2, 3]], None, Some(&uvs)).unwrap(),
    );

    let sock_path = dir.0.join("worker-exec.sock");
    let _server = spawn_listening_executor(&sock_path);
    let tc = toolchain();
    let sock_str = sock_path.to_string_lossy().into_owned();
    let exec_str = tc.executor_bin.to_string_lossy().into_owned();
    let comp_str = tc.compiler_bin.to_string_lossy().into_owned();
    let aot_str = tc.aot_path.to_string_lossy().into_owned();

    // 1. --backend native against live --listen socket + --time-parts on + --depth-prepass on + --dump-last
    let dump_native = dir.0.join("native.rgba32f");
    let (st, err, gpu_fds) = drive_worker(
        &dir,
        mesh_hash,
        &["--backend", "native", "--time-parts", "on", "--depth-prepass", "on"],
        &[
            ("LUDUS_NATIVE_GPU_SOCK", &sock_str),
            ("ATRIUM_SHADER_COMPILE_BIN", &comp_str),
        ],
        Some(&dump_native),
        true,
    );
    assert!(st.success(), "--backend native via socket failed:\n{err}");
    assert!(err.contains("ludus-worker: backend: native"), "missing backend line:\n{err}");
    assert!(err.contains("ludus-worker: adapter: atrium-native-cpu"), "wrong adapter:\n{err}");
    assert!(err.contains("ludus-worker: parts-us "), "missing parts-us:\n{err}");
    assert!(err.contains("ludus-worker: gpu-timestamps "), "missing gpu-timestamps:\n{err}");
    assert!(err.contains("ludus-worker: gpu-parts-us "), "missing gpu-parts-us:\n{err}");
    assert_eq!(gpu_fds, 0, "ludus-worker held /dev/atrium-gpu* fd");
    let dump_bytes = std::fs::read(&dump_native).unwrap();
    assert_eq!(dump_bytes.len(), 8 + 160 * 90 * 16);

    // 2. --backend native via LUDUS_NATIVE_GPU_EXEC child spawn
    let (st_exec, err_exec, gpu_fds_exec) = drive_worker(
        &dir,
        mesh_hash,
        &["--backend", "native"],
        &[
            ("LUDUS_NATIVE_GPU_EXEC", &exec_str),
            ("LUDUS_NATIVE_GPU_AOT", &aot_str),
            ("ATRIUM_SHADER_COMPILE_BIN", &comp_str),
        ],
        None,
        true,
    );
    assert!(st_exec.success(), "--backend native via exec failed:\n{err_exec}");
    assert!(err_exec.contains("ludus-worker: backend: native"), "{err_exec}");
    assert!(err_exec.contains("ludus-worker: adapter: atrium-native-cpu"), "{err_exec}");
    assert_eq!(gpu_fds_exec, 0);

    // 3. LUDUS_BACKEND=native env fallback, and CLI --backend native overriding LUDUS_BACKEND=vulkan
    let (st_env, err_env, _) = drive_worker(
        &dir,
        mesh_hash,
        &[],
        &[
            ("LUDUS_BACKEND", "native"),
            ("LUDUS_NATIVE_SOCKET", &sock_str),
        ],
        None,
        true,
    );
    assert!(st_env.success(), "LUDUS_BACKEND=native failed:\n{err_env}");
    assert!(err_env.contains("ludus-worker: backend: native"), "{err_env}");

    let (st_ovr, err_ovr, _) = drive_worker(
        &dir,
        mesh_hash,
        &["--backend", "native"],
        &[
            ("LUDUS_BACKEND", "vulkan"),
            ("LUDUS_NATIVE_GPU_SOCK", &sock_str),
        ],
        None,
        true,
    );
    assert!(st_ovr.success(), "CLI override to native failed:\n{err_ovr}");
    assert!(err_ovr.contains("ludus-worker: backend: native"), "{err_ovr}");

    // 4. Post-Gate-1.3 D1 default: FreeBSD/Atrium defaults to native; dev hosts
    // (Linux/macOS) keep vulkan, and `--backend vulkan` overrides LUDUS_BACKEND=native!
    drop(Vulkan::new(64, 64).expect("a Vulkan adapter"));
    #[cfg(not(target_os = "freebsd"))]
    {
        let (st_def, err_def, _) = drive_worker(&dir, mesh_hash, &[], &[], None, true);
        assert!(st_def.success(), "dev-host default vulkan failed:\n{err_def}");
        assert!(err_def.contains("ludus-worker: backend: vulkan"), "{err_def}");
        assert!(!err_def.contains("atrium-native"), "{err_def}");
    }
    #[cfg(target_os = "freebsd")]
    {
        let (st_def, err_def, _) = drive_worker(
            &dir,
            mesh_hash,
            &[],
            &[("LUDUS_NATIVE_GPU_SOCK", &sock_str)],
            None,
            true,
        );
        assert!(st_def.success(), "FreeBSD default native failed:\n{err_def}");
        assert!(err_def.contains("ludus-worker: backend: native"), "{err_def}");
    }

    let (st_vovr, err_vovr, _) = drive_worker(
        &dir,
        mesh_hash,
        &["--backend", "vulkan"],
        &[("LUDUS_BACKEND", "native")],
        None,
        true,
    );
    assert!(st_vovr.success(), "CLI override to vulkan failed:\n{err_vovr}");
    assert!(err_vovr.contains("ludus-worker: backend: vulkan"), "{err_vovr}");

    // 5. Invalid backend values and unreachable explicit LUDUS_NATIVE_GPU_SOCK MUST fail closed loudly!
    for (args, env) in [
        (&["--backend", "bogus"][..], &[][..]),
        (&[][..], &[("LUDUS_BACKEND", "unknown-backend")][..]),
        (
            &["--backend", "native"][..],
            &[("LUDUS_NATIVE_GPU_SOCK", "/nonexistent/atrium-missing-native.sock")][..],
        ),
    ] {
        let (st_bad, err_bad, _) = drive_worker(&dir, mesh_hash, args, env, None, false);
        assert!(
            !st_bad.success(),
            "expected failure for args={args:?} env={env:?}, stderr:\n{err_bad}"
        );
        assert!(
            !err_bad.contains("panicked at"),
            "must fail cleanly without panic:\n{err_bad}"
        );
    }
}

// =============================================================================
// Hostile-Wire Mock Server Regression Tests (Challenger 1 D1-D4 & Rev 1/2 Polish)
// =============================================================================

mod hostile_wire {
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use atrium_gpu_native_proto::{
        read_request, spirv_words_sha256, vertex_attrs_for_pipeline, vertex_layout_hash,
        write_response, AotCatalogEntry, GpuParts as WireGpuParts,
        GpuTimestampInfo as WireGpuTimestampInfo, QualityBias as WireQualityBias, Request,
        Response, ShaderStage, ShaderTarget, ShareFormat, ShareTarget, SystemShaderId,
        TargetBudget as WireTargetBudget, ThermalTier as WireThermalTier,
        CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHOW, CAP_TIMESTAMPS, DEFAULT_MRT_REMAP,
        MAX_FRAME_BYTES, MAX_TEXTURE_BYTES, PROTOCOL_VERSION,
    };
    use ludus_render::device::{
        BufferUse, Device, Draw, Error, Pass, PipelineDesc, Readback,
    };
    use ludus_render::native::NativeDevice;
    use ludus_render::quality::{QualityBias, TargetBudget, ThermalTier};

    const MOCK_W: u32 = 16;
    const MOCK_H: u32 = 16;
    const DUMMY_VS: &[u32] = &[0x0723_0203, 1, 0, 1, 0];
    const DUMMY_FS: &[u32] = &[0x0723_0203, 2, 0, 1, 0];
    const SHOWN_REMAP: [u8; 4] = [0xff, 0, 0xff, 0xff];

    fn mock_aot_catalog() -> Vec<AotCatalogEntry> {
        let vs_sha = spirv_words_sha256(DUMMY_VS);
        let fs_sha = spirv_words_sha256(DUMMY_FS);
        let shadow_attrs = vertex_attrs_for_pipeline(12, None, None, false, None).unwrap();
        let shadow_layout = vertex_layout_hash(&shadow_attrs);
        let scene_attrs = vertex_attrs_for_pipeline(12, None, None, false, None).unwrap();
        let scene_layout = vertex_layout_hash(&scene_attrs);
        let empty_layout = vertex_layout_hash(&[]);
        vec![
            AotCatalogEntry {
                id: SystemShaderId(1),
                stage: ShaderStage::Vertex,
                source_spirv_sha256: vs_sha,
                vertex_layout_hash: shadow_layout,
                mrt_remap: DEFAULT_MRT_REMAP,
            },
            AotCatalogEntry {
                id: SystemShaderId(2),
                stage: ShaderStage::Vertex,
                source_spirv_sha256: vs_sha,
                vertex_layout_hash: scene_layout,
                mrt_remap: DEFAULT_MRT_REMAP,
            },
            AotCatalogEntry {
                id: SystemShaderId(3),
                stage: ShaderStage::Fragment,
                source_spirv_sha256: fs_sha,
                vertex_layout_hash: empty_layout,
                mrt_remap: DEFAULT_MRT_REMAP,
            },
            AotCatalogEntry {
                id: SystemShaderId(4),
                stage: ShaderStage::Fragment,
                source_spirv_sha256: fs_sha,
                vertex_layout_hash: empty_layout,
                mrt_remap: SHOWN_REMAP,
            },
        ]
    }

    fn handshake_response() -> Response {
        Response::Handshake {
            server_version: PROTOCOL_VERSION,
            shader_target: ShaderTarget::Gfx1036,
            caps_flags: CAP_SHOW | CAP_EXPORT_SHARE | CAP_TIMESTAMPS | CAP_DYNAMIC_RENDER_SCALE,
            width: MOCK_W,
            height: MOCK_H,
            adapter_name: "mock-hostile-executor".to_string(),
            timestamp_info: Some(WireGpuTimestampInfo {
                valid_bits: 64,
                period_ns: 1.0,
                calibration_ratio: Some(1.0),
            }),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            aot_catalog: mock_aot_catalog(),
        }
    }

    fn default_ok_response(req: &Request) -> Response {
        match req {
            Request::Handshake { .. } => handshake_response(),
            Request::RenderPass { .. } => Response::RenderPass {
                last_scene_us: Some(42),
                pipelines_made: 1,
            },
            Request::SetTiming { .. } => Response::SetTiming {
                timestamp_info: Some(WireGpuTimestampInfo {
                    valid_bits: 64,
                    period_ns: 1.0,
                    calibration_ratio: Some(1.0),
                }),
            },
            Request::GetTiming => Response::GetTiming {
                cpu_parts: Some([(1, [10, 20, 30]); 4]),
                gpu_parts: Some(WireGpuParts {
                    shadow: (1, [5, 10, 15]),
                    depth_prepass: (0, [0, 0, 0]),
                    scene_colour: (1, [20, 30, 40]),
                    show: (0, [0, 0, 0]),
                }),
                timestamp_info: Some(WireGpuTimestampInfo {
                    valid_bits: 64,
                    period_ns: 1.0,
                    calibration_ratio: Some(1.0),
                }),
                last_scene_us: Some(42),
                pipelines_made: 1,
            },
            Request::GetTargetBudget => Response::TargetBudget {
                budget: WireTargetBudget {
                    target_frame_us: 16_667,
                    quality_bias: WireQualityBias::Balanced,
                    thermal_tier: WireThermalTier::Warm,
                },
            },
            Request::SetRenderScale { .. } => Response::Ok,
            Request::MakeReady { .. } => Response::MakeReady { pipelines_made: 1 },
            Request::ReadColour {
                start_row,
                row_count,
            } => Response::ReadColour {
                start_row: *start_row,
                row_count: *row_count,
                row_stride_bytes: MOCK_W * 16,
                data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 16],
            },
            Request::ReadVisibility {
                start_row,
                row_count,
            } => Response::ReadVisibility {
                start_row: *start_row,
                row_count: *row_count,
                row_stride_bytes: MOCK_W * 8,
                data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 8],
            },
            Request::ReadShown {
                start_row,
                row_count,
            } => Response::ReadShown {
                start_row: *start_row,
                row_count: *row_count,
                row_stride_bytes: MOCK_W * 4,
                data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 4],
            },
            Request::Shutdown => Response::Ok,
            _ => Response::Ok,
        }
    }

    struct MockSession {
        dev: NativeDevice,
        post_trigger_reqs: Arc<AtomicUsize>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockSession {
        /// Spawns a mock executor where `handler` returns:
        /// - `Some(Some(resp))` to send a custom hostile response (and start counting subsequent requests)
        /// - `Some(None)` to close the connection immediately without replying (EOF)
        /// - `None` to reply with the normal valid response for that request.
        fn spawn<F>(mut handler: F) -> Self
        where
            F: FnMut(&Request) -> Option<Option<Response>> + Send + 'static,
        {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            let _ = server_sock.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = server_sock.set_write_timeout(Some(Duration::from_secs(5)));
            let post_trigger_reqs = Arc::new(AtomicUsize::new(0));
            let post_clone = Arc::clone(&post_trigger_reqs);
            let triggered = Arc::new(AtomicBool::new(false));
            let trig_clone = Arc::clone(&triggered);

            let handle = thread::spawn(move || {
                while let Ok(req) = read_request(&mut server_sock) {
                    let is_shutdown = matches!(req, Request::Shutdown);
                    if trig_clone.load(Ordering::Acquire) {
                        post_clone.fetch_add(1, Ordering::AcqRel);
                    }
                    let resp_opt = match handler(&req) {
                        Some(Some(custom)) => {
                            trig_clone.store(true, Ordering::Release);
                            Some(custom)
                        }
                        Some(None) => {
                            trig_clone.store(true, Ordering::Release);
                            break;
                        }
                        None => Some(default_ok_response(&req)),
                    };
                    if let Some(resp) = resp_opt {
                        if write_response(&mut server_sock, &resp).is_err() {
                            break;
                        }
                    }
                    if is_shutdown {
                        break;
                    }
                }
            });

            let dev = NativeDevice::from_stream_with_compiler(client_sock, None, MOCK_W, MOCK_H)
                .expect("mock handshake must succeed");
            Self {
                dev,
                post_trigger_reqs,
                handle: Some(handle),
            }
        }

        fn post_trigger_count(&self) -> usize {
            self.post_trigger_reqs.load(Ordering::Acquire)
        }

        fn finish(mut self) {
            drop(self.dev);
            if let Some(h) = self.handle.take() {
                h.join().unwrap();
            }
        }
    }

    /// Renders a minimal shadow + scene pass via AOT catalog so readbacks & export_share are legal.
    fn render_minimal_scene(dev: &mut NativeDevice) {
        let vb = dev.create_buffer(BufferUse::Vertex, &[0u8; 36]).unwrap();
        let ib = dev.create_buffer(BufferUse::Index, &[0u8; 12]).unwrap();
        let shadow_target = dev.create_shadow_target(64).unwrap();
        let shadow_pipe = dev
            .create_pipeline(&PipelineDesc {
                vertex: DUMMY_VS,
                fragment: None,
                vertex_stride: 12,
                uv_offset: None,
                normal_offset: None,
                draw_constants: 16,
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
        let scene_pipe = dev
            .create_pipeline(&PipelineDesc {
                vertex: DUMMY_VS,
                fragment: Some(DUMMY_FS),
                vertex_stride: 12,
                uv_offset: None,
                normal_offset: None,
                draw_constants: 16,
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
        let draw = Draw {
            vertices: vb,
            indices: ib,
            index_count: 3,
            constants: vec![0u8; 16],
            texture: None,
            pipeline: None,
            rows: None,
            joints: None,
            own: None,
        };
        dev.render(&Pass {
            pipeline: shadow_pipe,
            shadow: shadow_target,
            clear: [0.0; 4],
            frame_constants: &[],
            depth_prepass: &[],
            draws: std::slice::from_ref(&draw),
            show: None,
            lights: None,
            far_shadows: [None, None],
        })
        .unwrap();
        dev.render(&Pass {
            pipeline: scene_pipe,
            shadow: shadow_target,
            clear: [0.0; 4],
            frame_constants: &[],
            depth_prepass: &[],
            draws: std::slice::from_ref(&draw),
            show: None,
            lights: None,
            far_shadows: [None, None],
        })
        .unwrap();
    }

    #[test]
    fn native_hostile_wire_mismatched_opcodes_rejected_and_poison_session() {
        // 1. ReadColour receiving ReadShown (matching stride/len) -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ReadColour {
                    start_row,
                    row_count,
                } => Some(Some(Response::ReadShown {
                    start_row: *start_row,
                    row_count: *row_count,
                    row_stride_bytes: MOCK_W * 16,
                    data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 16],
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(sess.dev.read_colour(), Err(Error::Device(_))));
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 2. ReadVisibility receiving ReadColour (matching stride/len) -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ReadVisibility {
                    start_row,
                    row_count,
                } => Some(Some(Response::ReadColour {
                    start_row: *start_row,
                    row_count: *row_count,
                    row_stride_bytes: MOCK_W * 8,
                    data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 8],
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(sess.dev.read_visibility(), Err(Error::Device(_))));
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 3. ReadShown receiving ReadColour (matching stride/len) -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ReadShown {
                    start_row,
                    row_count,
                } => Some(Some(Response::ReadColour {
                    start_row: *start_row,
                    row_count: *row_count,
                    row_stride_bytes: MOCK_W * 4,
                    data: vec![0u8; (*row_count as usize) * (MOCK_W as usize) * 4],
                })),
                _ => None,
            });
            sess.dev.set_readback(Readback::Shown);
            render_minimal_scene(&mut sess.dev);
            let mut out = Vec::new();
            assert!(matches!(sess.dev.read_shown(&mut out), Err(Error::Device(_))));
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 4. DestroyBuffer receiving non-Ok response -> poisons session locally.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::DestroyBuffer { .. } => {
                    Some(Some(Response::MakeReady { pipelines_made: 0 }))
                }
                _ => None,
            });
            let buf = sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]).unwrap();
            sess.dev.destroy_buffer(buf);
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[2u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 5. DestroyTexture receiving non-Ok response -> poisons session locally.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::DestroyTexture { .. } => {
                    Some(Some(Response::MakeReady { pipelines_made: 0 }))
                }
                _ => None,
            });
            let tex = sess.dev.create_texture(2, 2, &[0u8; 16]).unwrap();
            sess.dev.destroy_texture(tex);
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[2u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 6. SetReadback receiving non-Ok response -> poisons session locally.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::SetReadback { .. } => {
                    Some(Some(Response::MakeReady { pipelines_made: 0 }))
                }
                _ => None,
            });
            sess.dev.set_readback(Readback::Shown);
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[2u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }
    }

    #[test]
    fn native_hostile_wire_get_timing_error_poisons_session() {
        // 1. GetTiming -> Response::Error poisons session; subsequent calls fail locally without hitting wire.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::GetTiming => Some(Some(Response::Error {
                    code: 2,
                    message: "hostile timing error".to_string(),
                })),
                _ => None,
            });
            sess.dev.time_parts();
            assert!(sess.dev.parts().is_none());
            assert!(sess.dev.parts().is_none());
            assert!(sess.dev.gpu_parts().is_none());
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 2. GetTiming -> unexpected Response::Ok poisons session.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::GetTiming => Some(Some(Response::Ok)),
                _ => None,
            });
            sess.dev.time_parts();
            assert!(sess.dev.parts().is_none());
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 3. GetTiming -> peer EOF poisons session.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::GetTiming => Some(None),
                _ => None,
            });
            sess.dev.time_parts();
            assert!(sess.dev.parts().is_none());
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }
    }

    #[test]
    fn native_hostile_wire_export_share_metadata_and_code4_poison_session() {
        // 1. Wrong dimensions/stride/size/format with has_fd=false -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ExportShare { .. } => Some(Some(Response::ExportShare {
                    width: 9999,
                    height: 1,
                    stride_bytes: 0,
                    size_bytes: 0,
                    format: ShareFormat::Rgba8Unorm,
                    has_fd: false,
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(
                sess.dev.export_share(ShareTarget::Colour),
                Err(Error::Device(_))
            ));
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 2. Mismatched format with has_fd=true and NO SCM_RIGHTS sent -> fails fast BEFORE recv_share_fd!
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ExportShare { .. } => Some(Some(Response::ExportShare {
                    width: MOCK_W,
                    height: MOCK_H,
                    stride_bytes: MOCK_W * 16,
                    size_bytes: u64::from(MOCK_W * 16) * u64::from(MOCK_H),
                    format: ShareFormat::Rgba8Unorm,
                    has_fd: true,
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            let t0 = Instant::now();
            assert!(matches!(
                sess.dev.export_share(ShareTarget::Colour),
                Err(Error::Device(_))
            ));
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "malformed ExportShare metadata must fail before blocking in recv_share_fd"
            );
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 3. Undersized size_bytes < stride_bytes * height -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ExportShare { .. } => Some(Some(Response::ExportShare {
                    width: MOCK_W,
                    height: MOCK_H,
                    stride_bytes: MOCK_W * 16,
                    size_bytes: u64::from(MOCK_W * 16) * u64::from(MOCK_H) - 1,
                    format: ShareFormat::Rgba32F,
                    has_fd: false,
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(
                sess.dev.export_share(ShareTarget::Colour),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 4. Oversized size_bytes > MAX_TEXTURE_BYTES -> Err(Error::Device) + poisoned.
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ExportShare { .. } => Some(Some(Response::ExportShare {
                    width: MOCK_W,
                    height: MOCK_H,
                    stride_bytes: MOCK_W * 16,
                    size_bytes: MAX_TEXTURE_BYTES + 1,
                    format: ShareFormat::Rgba32F,
                    has_fd: false,
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(
                sess.dev.export_share(ShareTarget::Colour),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }

        // 5. Response::Error { code: 4 } MUST poison session unconditionally (no code != 4 exemption).
        {
            let mut sess = MockSession::spawn(|req| match req {
                Request::ExportShare { .. } => Some(Some(Response::Error {
                    code: 4,
                    message: "unsupported".to_string(),
                })),
                _ => None,
            });
            render_minimal_scene(&mut sess.dev);
            assert!(matches!(
                sess.dev.export_share(ShareTarget::Colour),
                Err(Error::Device(_))
            ));
            assert!(matches!(
                sess.dev.create_buffer(BufferUse::Vertex, &[1u8; 16]),
                Err(Error::Device(_))
            ));
            assert_eq!(sess.post_trigger_count(), 0);
            sess.finish();
        }
    }

    #[test]
    fn native_readback_invalidates_timing_cache_and_drop_shuts_down_poisoned_stream() {
        // 1. read_colour() and read_visibility() invalidate cached GetTiming snapshots.
        {
            let timing_reqs = Arc::new(AtomicUsize::new(0));
            let timing_clone = Arc::clone(&timing_reqs);
            let mut sess = MockSession::spawn(move |req| {
                if matches!(req, Request::GetTiming) {
                    timing_clone.fetch_add(1, Ordering::AcqRel);
                }
                None
            });
            sess.dev.time_parts();
            render_minimal_scene(&mut sess.dev);

            assert!(sess.dev.parts().is_some());
            assert_eq!(timing_reqs.load(Ordering::Acquire), 1);
            // Second call uses cache.
            assert!(sess.dev.parts().is_some());
            assert_eq!(timing_reqs.load(Ordering::Acquire), 1);
            // read_colour invalidates timing cache.
            let _ = sess.dev.read_colour().unwrap();
            assert!(sess.dev.parts().is_some());
            assert_eq!(timing_reqs.load(Ordering::Acquire), 2);
            // read_visibility invalidates timing cache.
            let _ = sess.dev.read_visibility().unwrap();
            assert!(sess.dev.parts().is_some());
            assert_eq!(timing_reqs.load(Ordering::Acquire), 3);
            sess.finish();
        }

        // 2. Dropping a poisoned NativeDevice unconditionally shuts down the stream so peer sees immediate EOF.
        {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            let _ = server_sock.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = server_sock.set_write_timeout(Some(Duration::from_secs(5)));
            let eof_elapsed = Arc::new(std::sync::Mutex::new(None::<Duration>));
            let eof_clone = Arc::clone(&eof_elapsed);

            let handle = thread::spawn(move || {
                // Handshake
                let req = read_request(&mut server_sock).unwrap();
                assert!(matches!(req, Request::Handshake { .. }));
                write_response(&mut server_sock, &handshake_response()).unwrap();
                // Next request -> return Response::Error to poison NativeDevice
                let _ = read_request(&mut server_sock).unwrap();
                write_response(
                    &mut server_sock,
                    &Response::Error {
                        code: 1,
                        message: "poison".to_string(),
                    },
                )
                .unwrap();
                // Wait for EOF when NativeDevice drops (without sending Request::Shutdown).
                let t0 = Instant::now();
                let res = read_request(&mut server_sock);
                assert!(res.is_err(), "expected immediate EOF after poisoned Drop");
                *eof_clone.lock().unwrap() = Some(t0.elapsed());
            });

            let mut dev =
                NativeDevice::from_stream_with_compiler(client_sock, None, MOCK_W, MOCK_H).unwrap();
            assert!(matches!(
                dev.create_buffer(BufferUse::Vertex, &[0u8; 16]),
                Err(Error::Device(_))
            ));
            drop(dev);
            handle.join().unwrap();
            let elapsed = eof_elapsed.lock().unwrap().expect("peer observed EOF");
            assert!(
                elapsed < Duration::from_secs(1),
                "poisoned Drop took too long to close socket: {elapsed:?}"
            );
        }
    }

    #[test]
    fn native_device_target_budget_and_set_render_scale_prevalidation() {
        let scale_reqs = Arc::new(AtomicUsize::new(0));
        let scale_reqs_srv = Arc::clone(&scale_reqs);
        let mut sess = MockSession::spawn(move |req| {
            if let Request::SetRenderScale {
                render_width,
                render_height,
            } = req
            {
                assert_eq!(*render_width, 12);
                assert_eq!(*render_height, 10);
                scale_reqs_srv.fetch_add(1, Ordering::AcqRel);
            }
            Some(Some(default_ok_response(req)))
        });

        let budget = sess.dev.target_budget().expect("target_budget must return Some");
        assert_eq!(
            budget,
            TargetBudget {
                target_frame_us: 16_667,
                quality_bias: QualityBias::Balanced,
                thermal_tier: ThermalTier::Warm,
            }
        );

        // Out-of-bounds scale is caught locally as Error::Invalid without poisoning session!
        assert!(matches!(sess.dev.set_render_scale(0, 10), Err(Error::Invalid(_))));
        assert!(matches!(
            sess.dev.set_render_scale(MOCK_W + 1, 10),
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            sess.dev.set_render_scale(10, MOCK_H + 1),
            Err(Error::Invalid(_))
        ));
        assert_eq!(scale_reqs.load(Ordering::Acquire), 0);

        // Valid scale crosses the wire cleanly and leaves session healthy.
        sess.dev
            .set_render_scale(12, 10)
            .expect("valid SetRenderScale must succeed");
        assert_eq!(scale_reqs.load(Ordering::Acquire), 1);
        sess.finish();
    }
}

#[test]
fn stage3b_sealed_budget_to_live_executor_renderer_drs_and_fixed_override() {
    use atrium_gpu_native_proto::{
        QualityBias, TargetBudget, ThermalTier, ATTESTATION_KEY_GEN_BUDGET_BYTES,
    };
    use std::os::unix::fs::PermissionsExt;

    let spawn_with_budget = |dir: &Path, tag: &str, budget: TargetBudget| -> (PathBuf, ChildGuard) {
        let tc = toolchain();
        let sock_path = dir.join(format!("{tag}.sock"));
        let key_path = dir.join(format!("{tag}.key48"));
        let _ = std::fs::remove_file(&sock_path);

        let mut payload48 = [0u8; ATTESTATION_KEY_GEN_BUDGET_BYTES];
        payload48[..32].fill(0x5Au8);
        payload48[32..40].copy_from_slice(&7u64.to_le_bytes());
        payload48[40..48].copy_from_slice(&budget.encode_sealed_tail().expect("sealed tail"));
        std::fs::write(&key_path, payload48).expect("write 48B key file");
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600");

        let child = Command::new(&tc.executor_bin)
            .args(["--backend", "cpu", "--listen"])
            .arg(&sock_path)
            .args(["--aot"])
            .arg(&tc.aot_path)
            .args(["--target", "gfx1036"])
            .env("ATRIUM_SHADER_ATTEST_KEY_FILE", &key_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn executor with 48B key+budget file");
        let guard = ChildGuard(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sock_path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                sock_path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        (sock_path, guard)
    };

    let dir = std::env::temp_dir().join(format!("ludus-stage3b-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let shaders = ShaderFiles::read(&common::shaders()).expect("read shaders");
    let snap = aot_system_scene(0.0, 0.0);

    // Arm A: Responsive 120 FPS budget -> live sync + DRS scale-down + full-resolution upscaled frame.
    let resp_budget = TargetBudget {
        target_frame_us: 8_333,
        quality_bias: QualityBias::Responsive,
        thermal_tier: ThermalTier::Nominal,
    };
    let (sock_resp, _guard_resp) = spawn_with_budget(&dir, "resp", resp_budget);
    let dev = NativeDevice::connect_socket_with_compiler(&sock_resp, None, 64, 48)
        .expect("connect responsive executor");
    let mut renderer = Renderer::new(dev, &shaders.shaders(), 64).expect("Renderer::new");
    renderer.set_readback(ludus_render::device::Readback::Shown);
    assert_eq!(
        renderer.set_live_quality_sync(true),
        Some(ludus_render::TargetBudget {
            target_frame_us: 8_333,
            quality_bias: ludus_render::QualityBias::Responsive,
            thermal_tier: ludus_render::ThermalTier::Nominal,
        })
    );
    assert!(renderer.live_quality_sync());

    let f1 = renderer.render(&snap).expect("render frame 1 at 100%");
    assert_eq!(f1.shown.len(), 64 * 48 * 4);
    assert!(f1.shown.iter().any(|&b| b > 0), "frame 1 must not be all black");

    // Simulate a severe frame-time spike (3x 8.33 ms budget) -> DRS scales down below 64x48.
    let d_drop = renderer.quality_controller_mut().observe_frame(25_000);
    assert!(
        d_drop.render_width < 64 && d_drop.render_height < 48,
        "expected DRS scale-down under 3x spike, got {d_drop:?}"
    );
    let f2 = renderer.render(&snap).expect("render frame 2 at scaled DRS");
    assert_eq!(
        f2.shown.len(),
        64 * 48 * 4,
        "scaled DRS frame must still upscale to full 64x48 output"
    );
    assert!(f2.shown.iter().any(|&b| b > 0), "upscaled frame 2 must not be all black");
    drop(renderer);

    // Arm B: Per-app Fixed override + Critical thermal -> stays strictly locked at 64x48 (100%).
    let fixed_budget = TargetBudget {
        target_frame_us: 8_333,
        quality_bias: QualityBias::Fixed,
        thermal_tier: ThermalTier::Critical,
    };
    let (sock_fixed, _guard_fixed) = spawn_with_budget(&dir, "fixed", fixed_budget);
    let dev_f = NativeDevice::connect_socket_with_compiler(&sock_fixed, None, 64, 48)
        .expect("connect fixed executor");
    let mut renderer_f = Renderer::new(dev_f, &shaders.shaders(), 64).expect("Renderer::new");
    assert_eq!(
        renderer_f.set_live_quality_sync(true),
        Some(ludus_render::TargetBudget {
            target_frame_us: 8_333,
            quality_bias: ludus_render::QualityBias::Fixed,
            thermal_tier: ludus_render::ThermalTier::Critical,
        })
    );
    let d_fixed = renderer_f.quality_controller_mut().observe_frame(50_000);
    assert_eq!((d_fixed.render_width, d_fixed.render_height), (64, 48));
    drop(renderer_f);

    // Negative control: ludus-worker rejects invalid --quality argument.
    let worker_bin = PathBuf::from(env!("CARGO_BIN_EXE_ludus-worker"));
    let bad_cli = Command::new(&worker_bin)
        .args(["--quality", "bogus", "--shaders"])
        .arg(common::shaders())
        .output()
        .expect("run ludus-worker --quality bogus");
    assert!(
        !bad_cli.status.success(),
        "ludus-worker must fail closed on invalid --quality value"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn visbuf_matches_forward_and_worker_cli_rejects_bogus() {
    let _alone = common::alone();
    let shaders = ShaderFiles::read(&common::shaders()).expect("read shaders");
    let snap = aot_system_scene(0.35, 0.2);

    // 1. Forward render (default visbuf = false, depth_prepass = true).
    let dev_fwd = spawn_native_device(64, 48);
    let mut r_fwd = Renderer::new(dev_fwd, &shaders.shaders(), 64).expect("Renderer::new fwd");
    assert!(!r_fwd.visbuf_enabled(), "VisBuf must default to OFF (Decision D8)");
    r_fwd.set_readback(Readback::Check);
    let f_fwd = r_fwd.render(&snap).expect("render forward Check");
    r_fwd.set_readback(Readback::Shown);
    let s_fwd = r_fwd.render(&snap).expect("render forward Shown");
    drop(r_fwd);

    // 2. VisBuf render (visbuf = true on the exact same scene).
    let dev_vb = spawn_native_device(64, 48);
    let mut r_vb = Renderer::new(dev_vb, &shaders.shaders(), 64).expect("Renderer::new vb");
    assert!(
        r_vb.set_visbuf(true).expect("enable visbuf on NativeDevice"),
        "set_visbuf(true) must return Ok(true) when CAP_VISBUF is advertised"
    );
    assert!(r_vb.visbuf_enabled());
    r_vb.set_readback(Readback::Check);
    let f_vb = r_vb.render(&snap).expect("render visbuf Check");
    r_vb.set_readback(Readback::Shown);
    let s_vb = r_vb.render(&snap).expect("render visbuf Shown");
    drop(r_vb);

    // Exact placement ID parity across the entire framebuffer.
    assert_eq!(f_fwd.visibility.len(), f_vb.visibility.len());
    for (i, (&a, &b)) in f_fwd.visibility.iter().zip(f_vb.visibility.iter()).enumerate() {
        assert_eq!(a.map(|x| x.0), b.map(|x| x.0), "placement id mismatch at pixel {i}");
    }

    // Tight linear colour & sRGB shown parity.
    assert_eq!(f_fwd.colour.len(), f_vb.colour.len());
    let mut max_col = 0.0f32;
    for (&a, &b) in f_fwd.colour.iter().zip(f_vb.colour.iter()) {
        for c in 0..4 {
            max_col = max_col.max((a[c] - b[c]).abs());
        }
    }
    assert!(
        max_col <= 1e-3,
        "VisBuf vs Forward linear colour max diff {max_col} exceeds 1e-3"
    );

    assert_eq!(s_fwd.shown.len(), s_vb.shown.len());
    let max_shown = s_fwd
        .shown
        .iter()
        .zip(s_vb.shown.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_shown <= 1,
        "VisBuf vs Forward sRGB shown max diff {max_shown} exceeds 1 LSB"
    );
    assert!(
        s_vb.shown.iter().any(|&b| b > 0),
        "VisBuf rendered frame must not be all black"
    );

    // Negative control: ludus-worker rejects invalid --visbuf value cleanly.
    let worker_bin = PathBuf::from(env!("CARGO_BIN_EXE_ludus-worker"));
    let bad_cli = Command::new(&worker_bin)
        .args(["--visbuf", "bogus", "--shaders"])
        .arg(common::shaders())
        .output()
        .expect("run ludus-worker --visbuf bogus");
    assert!(
        !bad_cli.status.success(),
        "ludus-worker must fail closed on invalid --visbuf value"
    );
}

