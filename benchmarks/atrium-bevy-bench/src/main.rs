//! `atrium-bevy-bench` — cross-platform Bevy 3D heavy benchmark & vertical slice.
//!
//! Runs on Linux/macOS/Windows via `--features desktop` (stock Bevy `wgpu`
//! renderer, windowed or `--headless` offscreen), natively on Atrium via
//! `--no-default-features --features atrium-native` (`bevy-atrium` → `fresco-3d`
//! → `ludus-render` → `atrium-gpu-native-executor`), or renderer-free via
//! `--no-default-features --features atrium-core` (`bevy/3d_api` only).

mod camera;
mod config;
mod metrics;
mod scene;

use std::process::ExitCode;
use std::time::Duration;

use bevy::app::ScheduleRunnerPlugin;
use bevy::prelude::*;

use crate::config::{parse_args, usage, BenchConfig, ParseOutcome};
use crate::metrics::{tick_metrics_system, BenchMetrics};
use crate::scene::{animate_scene, setup_scene, HeadlessTarget, SceneStats};

fn main() -> ExitCode {
    let cfg = match parse_args(std::env::args().skip(1)) {
        Ok(ParseOutcome::Help) => {
            println!("{}", usage());
            return ExitCode::SUCCESS;
        }
        Ok(ParseOutcome::Config(c)) => c,
        Err(msg) => {
            eprintln!("atrium-bevy-bench: {msg}");
            return ExitCode::from(2);
        }
    };

    #[cfg(not(feature = "desktop"))]
    {
        if cfg.gltf_path.is_some() {
            eprintln!(
                "atrium-bevy-bench: --gltf is only supported with --features desktop (not available in atrium-native/atrium-core builds)"
            );
            return ExitCode::from(2);
        }
        if cfg.mode == crate::config::CameraMode::Interactive {
            eprintln!(
                "atrium-bevy-bench: --mode interactive requires --features desktop (use --mode flythrough for atrium-native/atrium-core builds)"
            );
            return ExitCode::from(2);
        }
    }

    #[cfg(any(feature = "desktop", not(feature = "atrium-native")))]
    {
        if cfg.present || cfg.fresco_socket.is_some() {
            eprintln!(
                "atrium-bevy-bench: --present and --fresco-socket require --no-default-features --features atrium-native"
            );
            return ExitCode::from(2);
        }
    }

    if let Some(ref p) = cfg.gltf_path {
        if !p.is_file() {
            eprintln!(
                "atrium-bevy-bench: --gltf path does not exist or is not a file: {}",
                p.display()
            );
            return ExitCode::from(2);
        }
    }

    run_app(cfg)
}

#[cfg(feature = "desktop")]
fn capture_desktop_adapter_info(
    adapter: Option<Res<bevy::render::renderer::RenderAdapterInfo>>,
    mut metrics: ResMut<BenchMetrics>,
) {
    if metrics.adapter_name == "unknown" {
        if let Some(info) = adapter {
            metrics.adapter_name = format!("{} ({:?})", info.name, info.backend);
        }
    }
}

#[cfg(feature = "desktop")]
fn run_app(cfg: BenchConfig) -> ExitCode {
    use bevy::window::{PresentMode, WindowResolution};

    let backend_label = if cfg.headless {
        "desktop-wgpu-headless"
    } else {
        "desktop-wgpu"
    };
    let mut app = App::new();

    if cfg.headless {
        app.add_plugins(
            DefaultPlugins
                .set(WindowPlugin {
                    primary_window: None,
                    exit_condition: bevy::window::ExitCondition::DontExit,
                    ..default()
                })
                .disable::<bevy::winit::WinitPlugin>()
                .add(ScheduleRunnerPlugin::run_loop(Duration::ZERO)),
        );
    } else {
        app.add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: format!(
                    "Atrium Bevy 3D Benchmark ({}, {}x{})",
                    cfg.preset.as_str(),
                    cfg.width,
                    cfg.height
                ),
                resolution: WindowResolution::new(cfg.width, cfg.height),
                present_mode: PresentMode::AutoNoVsync,
                ..default()
            }),
            ..default()
        }));
    }

    let bench_metrics = BenchMetrics::new(&cfg, backend_label);
    app.insert_resource(cfg)
        .insert_resource(SceneStats::default())
        .insert_resource(HeadlessTarget::default())
        .insert_resource(bench_metrics)
        .add_systems(Startup, setup_scene)
        .add_systems(
            Update,
            (
                capture_desktop_adapter_info,
                animate_scene,
                camera::update_flythrough_camera,
                camera::update_interactive_camera,
                tick_metrics_system,
            )
                .chain(),
        );

    let exit_code = app.run();
    if exit_code.is_success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
#[derive(Default)]
struct AtriumRunSummary {
    frames_rendered: u64,
    last_error: Option<String>,
    ppm_written: bool,
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
#[derive(Resource, Clone)]
struct SharedAtriumSummary(std::sync::Arc<std::sync::Mutex<AtriumRunSummary>>);

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
fn sync_atrium_metrics_system(
    atrium_stats: Res<bevy_atrium::AtriumFrameStats>,
    mut metrics: ResMut<BenchMetrics>,
    summary: Res<SharedAtriumSummary>,
    mut exit: MessageWriter<bevy::app::AppExit>,
) {
    if metrics.adapter_name == "unknown" && !atrium_stats.adapter_name.is_empty() {
        metrics.adapter_name = atrium_stats.adapter_name.clone();
    }
    if let Some(ref err) = atrium_stats.last_error {
        if let Ok(mut guard) = summary.0.lock() {
            guard.last_error = Some(err.clone());
        }
        eprintln!("atrium-bevy-bench: atrium-native render error: {err}");
        exit.write(bevy::app::AppExit::from_code(1));
    }
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
fn finalize_atrium_frame_system(world: &mut World) {
    let (frames_rendered, last_error, window_closed, width, height, adapter_name) = {
        let Some(atrium_stats) = world.get_resource::<bevy_atrium::AtriumFrameStats>() else {
            return;
        };
        (
            atrium_stats.frames_rendered,
            atrium_stats.last_error.clone(),
            atrium_stats.window_closed,
            atrium_stats.width,
            atrium_stats.height,
            atrium_stats.adapter_name.clone(),
        )
    };
    let summary = match world.get_resource::<SharedAtriumSummary>() {
        Some(s) => s.clone(),
        None => return,
    };

    if let Ok(mut guard) = summary.0.lock() {
        guard.frames_rendered = frames_rendered;
        if let Some(err) = last_error {
            guard.last_error = Some(err);
            world.write_message(bevy::app::AppExit::from_code(1));
            return;
        }
    }

    let should_finalize = world
        .get_resource::<BenchMetrics>()
        .is_some_and(|m| !m.reported && (m.ready_to_report || window_closed));
    if !should_finalize {
        return;
    }

    // Pull final CPU/GPU pass timings and compositor SHM stats once at report time.
    bevy_atrium::refresh_timing_stats(world);
    let (cpu_parts, gpu_parts, present_hand_over, present_shm, batch_stats) = {
        let s = world.resource::<bevy_atrium::AtriumFrameStats>();
        (
            s.cpu_parts,
            s.gpu_parts.map(|g| crate::metrics::GpuPassSummary {
                shadow: g.shadow,
                depth_prepass: g.depth_prepass,
                scene_colour: g.scene_colour,
                show: g.show,
            }),
            s.present_hand_over,
            s.present_shared_memory,
            (
                s.last_extract.batches,
                s.last_extract.batched_instances,
                s.last_extract.draw_units,
            ),
        )
    };

    let cfg = world.resource::<BenchConfig>().clone();
    let scene_stats = world.resource::<SceneStats>().clone();
    let report_res = {
        let mut metrics = world.resource_mut::<BenchMetrics>();
        if metrics.adapter_name == "unknown" && !adapter_name.is_empty() {
            metrics.adapter_name = adapter_name;
        }
        metrics.cpu_parts = cpu_parts;
        metrics.gpu_parts = gpu_parts;
        metrics.present_hand_over = present_hand_over;
        metrics.batch_stats = Some(batch_stats);
        if cfg.present {
            metrics.present_shared_memory = Some(present_shm);
        }
        crate::metrics::emit_report(&cfg, &scene_stats, &mut metrics)
    };
    if let Err(msg) = report_res {
        if let Ok(mut guard) = summary.0.lock() {
            guard.last_error = Some(msg);
        }
        world.write_message(bevy::app::AppExit::from_code(1));
        return;
    }

    if let Some(path) = cfg.dump_ppm.as_ref() {
        match bevy_atrium::capture_last_frame(world).and_then(|rgba| {
            bevy_atrium::write_rgba8_ppm(path, width, height, &rgba)
                .map_err(|e| format!("write PPM {}: {e}", path.display()))
        }) {
            Ok(()) => {
                if let Ok(mut guard) = summary.0.lock() {
                    guard.ppm_written = true;
                }
                eprintln!(
                    "atrium-bevy-bench: wrote {}x{} PPM frame to {}",
                    width,
                    height,
                    path.display()
                );
            }
            Err(msg) => {
                if let Ok(mut guard) = summary.0.lock() {
                    guard.last_error = Some(msg.clone());
                }
                eprintln!("atrium-bevy-bench: failed writing PPM: {msg}");
                world.write_message(bevy::app::AppExit::from_code(1));
            }
        }
    }
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
fn resolve_shaders_dir(explicit: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Some(v) = std::env::var_os("LUDUS_SHADERS_DIR").filter(|v| !v.is_empty()) {
        return std::path::PathBuf::from(v);
    }
    let repo_candidate = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("ludus-render")
        .join("shaders");
    if repo_candidate.is_dir() {
        return repo_candidate;
    }
    std::path::PathBuf::from("/share/ludus/shaders")
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-native"))]
fn run_app(mut cfg: BenchConfig) -> ExitCode {
    use bevy_atrium::{AtriumNativeConfig, AtriumNativePlugin, AtriumPresentTarget, AtriumRenderSet};

    if !cfg.present {
        cfg.headless = true;
        if cfg.frames == 0 {
            cfg.frames = 120;
        }
    }
    let shaders_dir = resolve_shaders_dir(cfg.shaders_dir.as_deref());
    let mut native_cfg = AtriumNativeConfig::new(cfg.width, cfg.height, shaders_dir);
    native_cfg.shadow_side = cfg.shadow_side;
    native_cfg.quality_auto = cfg.quality_auto;
    native_cfg.auto_batch = cfg.auto_batch;
    native_cfg.depth_prepass = match std::env::var("LUDUS_DEPTH_PREPASS").ok().as_deref() {
        Some("0") | Some("off") | Some("false") => false,
        Some("1") | Some("on") | Some("true") => true,
        _ => cfg.depth_prepass,
    };
    native_cfg.visbuf = if cfg.visbuf_explicit {
        cfg.visbuf
    } else {
        match std::env::var("LUDUS_VISBUF") {
            Ok(v) => match v.as_str() {
                "0" | "off" | "false" => false,
                "1" | "on" | "true" => true,
                other => {
                    eprintln!(
                        "atrium-bevy-bench: invalid LUDUS_VISBUF={other:?}; expected 0|1|on|off|true|false"
                    );
                    return ExitCode::FAILURE;
                }
            },
            Err(std::env::VarError::NotPresent) => cfg.visbuf,
            Err(std::env::VarError::NotUnicode(_)) => {
                eprintln!("atrium-bevy-bench: LUDUS_VISBUF must be valid UTF-8");
                return ExitCode::FAILURE;
            }
        }
    };
    cfg.visbuf = native_cfg.visbuf;
    // Headless benchmark frames run readback-free (`Readback::None`); `--dump-ppm`
    // fetches the final frame once on demand via `capture_last_frame`.
    native_cfg.keep_last_frame = false;
    native_cfg.time_parts = true;
    let title = format!(
        "Atrium Bevy 3D Benchmark ({}, {}x{})",
        cfg.preset.as_str(),
        cfg.width,
        cfg.height
    );
    native_cfg.present = if let Some(ref sock) = cfg.fresco_socket {
        AtriumPresentTarget::FrescoSocket {
            socket_path: sock.clone(),
            title,
        }
    } else if cfg.present {
        AtriumPresentTarget::FrescoDefault { title }
    } else {
        AtriumPresentTarget::None
    };

    let want_ppm = cfg.dump_ppm.is_some();
    let backend_label = if native_cfg.present.is_enabled() {
        "atrium-native-frescod"
    } else {
        "atrium-native-agnp"
    };
    let mut bench_metrics = BenchMetrics::new(&cfg, backend_label);
    bench_metrics.defer_report = true;
    bench_metrics.depth_prepass = Some(native_cfg.depth_prepass);
    bench_metrics.visbuf = Some(native_cfg.visbuf);
    bench_metrics.auto_batch = Some(native_cfg.auto_batch);
    bench_metrics.per_frame_readback = native_cfg.present.is_enabled();

    let shared_summary = SharedAtriumSummary(std::sync::Arc::new(std::sync::Mutex::new(
        AtriumRunSummary::default(),
    )));
    let summary_reader = shared_summary.clone();

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::ZERO)),
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        bevy::image::ImagePlugin::default(),
        AtriumNativePlugin::new(native_cfg),
    ))
    .insert_resource(cfg)
    .insert_resource(SceneStats::default())
    .insert_resource(HeadlessTarget::default())
    .insert_resource(bench_metrics)
    .insert_resource(shared_summary)
    .add_systems(Startup, setup_scene)
    .add_systems(
        Update,
        (
            sync_atrium_metrics_system,
            animate_scene,
            camera::update_flythrough_camera,
            tick_metrics_system,
        )
            .chain(),
    )
    .add_systems(PostUpdate, finalize_atrium_frame_system.after(AtriumRenderSet));

    let exit_code = app.run();
    let summary = summary_reader
        .0
        .lock()
        .map(|g| (g.frames_rendered, g.last_error.clone(), g.ppm_written))
        .unwrap_or((0, Some("summary mutex poisoned".to_string()), false));
    if let Some(err) = summary.1 {
        eprintln!("atrium-bevy-bench: fatal atrium-native error: {err}");
        return ExitCode::FAILURE;
    }
    if summary.0 == 0 {
        eprintln!("atrium-bevy-bench: atrium-native rendered 0 frames");
        return ExitCode::FAILURE;
    }
    if want_ppm && !summary.2 {
        eprintln!("atrium-bevy-bench: requested --dump-ppm was not written");
        return ExitCode::FAILURE;
    }
    if exit_code.is_success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(all(
    not(feature = "desktop"),
    not(feature = "atrium-native"),
    feature = "atrium-core"
))]
fn run_app(mut cfg: BenchConfig) -> ExitCode {
    // Renderer-agnostic ECS/3d_api harness (zero wgpu/winit).
    cfg.headless = true;
    if cfg.frames == 0 {
        cfg.frames = 120;
    }
    let mut bench_metrics = BenchMetrics::new(&cfg, "atrium-core-3d-api");
    bench_metrics.adapter_name = "atrium-core (ecs-only, no gpu renderer attached)".to_string();

    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins.set(ScheduleRunnerPlugin::run_loop(Duration::ZERO)),
        bevy::asset::AssetPlugin::default(),
        bevy::mesh::MeshPlugin,
        bevy::image::ImagePlugin::default(),
    ))
    .insert_resource(cfg)
    .insert_resource(SceneStats::default())
    .insert_resource(HeadlessTarget::default())
    .insert_resource(bench_metrics)
    .add_systems(Startup, setup_scene)
    .add_systems(
        Update,
        (
            animate_scene,
            camera::update_flythrough_camera,
            tick_metrics_system,
        )
            .chain(),
    );

    let exit_code = app.run();
    if exit_code.is_success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(all(not(feature = "desktop"), not(feature = "atrium-core")))]
fn run_app(_cfg: BenchConfig) -> ExitCode {
    eprintln!(
        "atrium-bevy-bench: enable --features desktop, --features atrium-native, or --features atrium-core"
    );
    ExitCode::from(2)
}
