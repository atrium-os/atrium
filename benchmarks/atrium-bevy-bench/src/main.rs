//! `atrium-bevy-bench` — cross-platform Bevy 3D heavy benchmark & vertical slice.
//!
//! Runs on Linux/macOS/Windows today via `--features desktop` (stock Bevy `wgpu`
//! renderer, windowed or `--headless` offscreen) and compiles renderer-free
//! via `--no-default-features --features atrium-core` (`bevy/3d_api` only) for
//! FreeBSD cross-builds and the upcoming `bevy_atrium` (`fresco-3d`) plugin.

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

    app.run();
    ExitCode::SUCCESS
}

#[cfg(all(not(feature = "desktop"), feature = "atrium-core"))]
fn run_app(mut cfg: BenchConfig) -> ExitCode {
    // Renderer-agnostic ECS/3d_api harness (zero wgpu/winit). Ready to mount
    // `bevy_atrium::AtriumFrescoPlugin` once Stage 1.3 flips on silicon.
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

    app.run();
    ExitCode::SUCCESS
}

#[cfg(all(not(feature = "desktop"), not(feature = "atrium-core")))]
fn run_app(_cfg: BenchConfig) -> ExitCode {
    eprintln!("atrium-bevy-bench: enable either --features desktop or --features atrium-core");
    ExitCode::from(2)
}
