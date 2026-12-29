//! Bevy [`Plugin`] driving Atrium's native retained renderer
//! (`ludus-render::Renderer<NativeDevice>` → `atrium-gpu-native-executor`).

use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use atrium_gpu_native_proto::ShaderTarget;
use bevy::prelude::*;
use bevy::transform::{TransformPlugin, TransformSystems};
use ludus_render::device::{Device, Readback};
use ludus_render::native::{ExecutorSpawnConfig, NativeDevice};
use ludus_render::{QualityDecision, Renderer, ShaderFiles, TargetBudget};

use crate::extract::{extract_snapshot, ExtractStats, RetainedAssetCache};

/// Maximum render surface side accepted by [`AtriumNativeConfig`].
pub const MAX_SURFACE_EXTENT: u32 = 4096;

/// Transport selector for connecting [`NativeDevice`] to `atrium-gpu-native-executor`.
#[derive(Debug, Clone)]
pub enum AtriumTransport {
    /// Use `NativeDevice::new(width, height)` (connects to
    /// `/atrium/sockets/aqueduct-gpu.sock` on FreeBSD jails, or honors
    /// `LUDUS_NATIVE_GPU_SOCK` / `LUDUS_NATIVE_GPU_EXEC` on dev hosts).
    Default,
    /// Connect to an explicit Unix domain socket serving `AGNP`.
    Socket {
        socket_path: PathBuf,
        compiler_bin: Option<PathBuf>,
    },
    /// Spawn a dedicated child `atrium-gpu-native-executor --backend cpu --transport stdin`.
    SpawnCpu {
        executor_bin: Option<PathBuf>,
        compiler_bin: Option<PathBuf>,
        aot_path: Option<PathBuf>,
        target: Option<ShaderTarget>,
        cache_dir: Option<PathBuf>,
    },
}

impl Default for AtriumTransport {
    fn default() -> Self {
        Self::Default
    }
}

/// Configuration for [`AtriumNativePlugin`].
#[derive(Resource, Debug, Clone)]
pub struct AtriumNativeConfig {
    pub width: u32,
    pub height: u32,
    /// Shadow map side in pixels (`64..=8192`).
    pub shadow_side: u32,
    /// Directory containing Ludus SPIR-V shaders (`.spv`).
    pub shaders_dir: PathBuf,
    /// Enable depth pre-pass (default `true`, matching Stage 1.1 silicon result).
    pub depth_prepass: bool,
    /// Enable live §5 System Quality Control (`Renderer::set_live_quality_sync`).
    pub quality_auto: bool,
    /// Optional explicit §5 [`TargetBudget`] applied directly (useful for host DRS tests).
    pub target_budget_override: Option<TargetBudget>,
    /// Keep the latest `shown` RGBA8 frame buffer in [`AtriumFrameStats::last_shown_rgba`].
    pub keep_last_frame: bool,
    /// Transport used to open [`NativeDevice`].
    pub transport: AtriumTransport,
}

impl AtriumNativeConfig {
    pub fn new(width: u32, height: u32, shaders_dir: impl Into<PathBuf>) -> Self {
        Self {
            width,
            height,
            shadow_side: 512,
            shaders_dir: shaders_dir.into(),
            depth_prepass: true,
            quality_auto: false,
            target_budget_override: None,
            keep_last_frame: true,
            transport: AtriumTransport::Default,
        }
    }
}

/// Per-frame telemetry and optional latest RGBA8 framebuffer produced by [`AtriumNativePlugin`].
#[derive(Resource, Debug, Clone, Default)]
pub struct AtriumFrameStats {
    pub adapter_name: String,
    pub frames_rendered: u64,
    pub last_render_us: u64,
    pub total_uploaded_bytes: u64,
    pub last_extract: ExtractStats,
    pub last_lights_left_out: u64,
    pub last_blended_left_out: u64,
    pub last_quality_decision: Option<QualityDecision>,
    pub last_error: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Latest RGBA8 (`width * height * 4` bytes) rendered frame when `keep_last_frame = true`.
    pub last_shown_rgba: Option<Vec<u8>>,
}

struct NativeRendererState {
    renderer: Renderer<NativeDevice>,
    width: u32,
    height: u32,
    keep_last_frame: bool,
}

/// System set in `PostUpdate` in which [`AtriumNativePlugin`] extracts the
/// Bevy world and renders the frame through `atrium-gpu-native-executor`.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AtriumRenderSet;

/// Bevy [`Plugin`] that renders Bevy 3D scenes directly through Atrium's native
/// retained 3D stack (`fresco-3d` → `ludus-render` → `NativeDevice` → `AGNP`).
#[derive(Debug, Clone)]
pub struct AtriumNativePlugin {
    pub config: AtriumNativeConfig,
}

impl AtriumNativePlugin {
    pub fn new(config: AtriumNativeConfig) -> Self {
        Self { config }
    }
}

impl Plugin for AtriumNativePlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<TransformPlugin>() {
            app.add_plugins(TransformPlugin);
        }
        let cfg = self.config.clone();
        let mut stats = AtriumFrameStats {
            width: cfg.width,
            height: cfg.height,
            ..Default::default()
        };

        match init_native_renderer(&cfg) {
            Ok(state) => {
                stats.adapter_name = state.renderer.device().name();
                stats.last_quality_decision = Some(state.renderer.quality_decision());
                app.insert_non_send(state);
            }
            Err(err) => {
                stats.adapter_name = "unavailable".to_string();
                stats.last_error = Some(err);
            }
        }

        app.insert_resource(cfg)
            .insert_resource(RetainedAssetCache::default())
            .insert_resource(stats)
            .configure_sets(
                PostUpdate,
                AtriumRenderSet.after(TransformSystems::Propagate),
            )
            .add_systems(PostUpdate, render_atrium_frame_system.in_set(AtriumRenderSet));
    }
}

fn init_native_renderer(cfg: &AtriumNativeConfig) -> Result<NativeRendererState, String> {
    if cfg.width == 0
        || cfg.height == 0
        || cfg.width > MAX_SURFACE_EXTENT
        || cfg.height > MAX_SURFACE_EXTENT
    {
        return Err(format!(
            "invalid render extent {}x{} (must be 1..={MAX_SURFACE_EXTENT})",
            cfg.width, cfg.height
        ));
    }
    let shadow_side = cfg.shadow_side.clamp(64, 8192);
    let shaders = ShaderFiles::read(&cfg.shaders_dir)
        .map_err(|e| format!("read shaders from {}: {e}", cfg.shaders_dir.display()))?;

    let device = match &cfg.transport {
        AtriumTransport::Default => NativeDevice::new(cfg.width, cfg.height)
            .map_err(|e| format!("NativeDevice::new: {e}"))?,
        AtriumTransport::Socket {
            socket_path,
            compiler_bin,
        } => NativeDevice::connect_socket_with_compiler(
            socket_path,
            compiler_bin.clone(),
            cfg.width,
            cfg.height,
        )
        .map_err(|e| format!("NativeDevice::connect_socket({}): {e}", socket_path.display()))?,
        AtriumTransport::SpawnCpu {
            executor_bin,
            compiler_bin,
            aot_path,
            target,
            cache_dir,
        } => NativeDevice::spawn_executor(
            cfg.width,
            cfg.height,
            ExecutorSpawnConfig {
                executor_bin: executor_bin.clone(),
                compiler_bin: compiler_bin.clone(),
                aot_path: aot_path.clone(),
                target: *target,
                cache_dir: cache_dir.clone(),
            },
        )
        .map_err(|e| format!("NativeDevice::spawn_executor: {e}"))?,
    };

    let mut renderer = Renderer::new(device, &shaders.shaders(), shadow_side)
        .map_err(|e| format!("Renderer::new: {e}"))?;
    renderer.set_readback(Readback::Shown);
    renderer.set_depth_prepass(cfg.depth_prepass);
    if let Some(budget) = cfg.target_budget_override {
        renderer.set_target_budget(budget);
    } else if cfg.quality_auto {
        let _ = renderer.set_live_quality_sync(true);
    }

    Ok(NativeRendererState {
        renderer,
        width: cfg.width,
        height: cfg.height,
        keep_last_frame: cfg.keep_last_frame,
    })
}

fn render_atrium_frame_system(world: &mut World) {
    let Some((width, height)) = world
        .get_non_send::<NativeRendererState>()
        .map(|s| (s.width, s.height))
    else {
        return;
    };

    let Some((snapshot, extract_stats)) = extract_snapshot(world, width, height) else {
        return;
    };

    let t0 = Instant::now();
    let render_res = {
        let mut state = world.non_send_mut::<NativeRendererState>();
        let keep = state.keep_last_frame;
        match state.renderer.render(&snapshot) {
            Ok(frame) => {
                let decision = state.renderer.quality_decision();
                let shown = keep.then_some(frame.shown);
                Ok((
                    frame.uploaded_bytes,
                    frame.lights_left_out,
                    frame.blended_left_out,
                    decision,
                    shown,
                ))
            }
            Err(e) => Err(format!("{e}")),
        }
    };
    let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);

    if let Some(mut stats) = world.get_resource_mut::<AtriumFrameStats>() {
        stats.last_extract = extract_stats;
        stats.last_render_us = elapsed_us;
        match render_res {
            Ok((uploaded, lights_out, blended_out, decision, shown)) => {
                stats.frames_rendered = stats.frames_rendered.saturating_add(1);
                stats.total_uploaded_bytes = stats.total_uploaded_bytes.saturating_add(uploaded);
                stats.last_lights_left_out = lights_out;
                stats.last_blended_left_out = blended_out;
                stats.last_quality_decision = Some(decision);
                stats.last_error = None;
                if let Some(bytes) = shown {
                    stats.last_shown_rgba = Some(bytes);
                }
            }
            Err(msg) => {
                stats.last_error = Some(msg);
            }
        }
    }
}

/// Write a binary `P6` PPM image from an RGBA8 framebuffer (`width * height * 4` bytes).
///
/// Validates dimensions against `1..=MAX_SURFACE_EXTENT`, writes to a fresh
/// `O_CREAT | O_EXCL` (`0600` on Unix) sibling temp file, and atomically renames
/// into place so symlinks are never followed and partial files are never left behind.
pub fn write_rgba8_ppm(path: &Path, width: u32, height: u32, rgba: &[u8]) -> io::Result<()> {
    if width == 0 || height == 0 || width > MAX_SURFACE_EXTENT || height > MAX_SURFACE_EXTENT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid PPM dimensions {width}x{height} (must be 1..={MAX_SURFACE_EXTENT})"),
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "image dimensions overflow"))?;
    if rgba.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("RGBA buffer length {} != expected {expected}", rgba.len()),
        ));
    }

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && *n != "." && *n != "..")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid PPM target path"))?;

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    const MAX_ATTEMPTS: usize = 64;
    let pid = std::process::id();

    let (tmp_path, file) = {
        let mut created = None;
        for _ in 0..MAX_ATTEMPTS {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            match opts.open(&candidate) {
                Ok(f) => {
                    created = Some((candidate, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate unique temp file for PPM output",
            )
        })?
    };

    let write_res = (|| -> io::Result<()> {
        let mut w = BufWriter::new(file);
        writeln!(w, "P6\n{width} {height}\n255")?;
        for px in rgba.chunks_exact(4) {
            w.write_all(&px[..3])?;
        }
        w.flush()
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}
