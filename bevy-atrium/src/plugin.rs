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
use bevy::app::AppExit;
use bevy::prelude::*;
use bevy::transform::{TransformPlugin, TransformSystems};
use ludus_render::device::{Device, GpuParts, GpuTimestampInfo, Readback};
use ludus_render::display::Display as FrescoDisplay;
use ludus_render::native::{ExecutorSpawnConfig, NativeDevice};
use ludus_render::{QualityDecision, Renderer, ShaderFiles, TargetBudget};

use crate::extract::{extract_snapshot_with_options, ExtractStats, RetainedAssetCache};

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

/// Optional live desktop presentation target (`frescod` double-buffered SHM window).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AtriumPresentTarget {
    /// Offscreen / headless only (no `frescod` window opened).
    #[default]
    None,
    /// Open a decorated top-level SHM window on the default Atrium `frescod` socket
    /// (`$FRESCO_SOCKET`, `/atrium/sockets/fresco/fresco.sock`, or `/tmp/frescod.sock`).
    FrescoDefault { title: String },
    /// Open a decorated top-level SHM window on an explicit `frescod` Unix socket.
    FrescoSocket { socket_path: PathBuf, title: String },
}

impl AtriumPresentTarget {
    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::None)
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
    /// Enable Step 1.4 Visibility Buffer + tile-classified compute shading (default `false`, Decision D8).
    pub visbuf: bool,
    /// Automatically group opaque and alpha-cutout entities sharing identical
    /// `(Mesh, AtriumMaterial)` into retained [`fresco_3d::InBatch`] instanced draws
    /// (default `true`).
    pub auto_batch: bool,
    /// Enable live §5 System Quality Control (`Renderer::set_live_quality_sync`).
    pub quality_auto: bool,
    /// Optional explicit §5 [`TargetBudget`] applied directly (useful for host DRS tests).
    pub target_budget_override: Option<TargetBudget>,
    /// Optional display refresh rate override in Hz (`MatchDisplay` DRS target);
    /// when `None`, queried automatically from `frescod` when presenting.
    pub display_refresh_hz: Option<u32>,
    /// Keep the latest `shown` RGBA8 frame buffer in [`AtriumFrameStats::last_shown_rgba`]
    /// on every frame (`Readback::Shown`). When `false` and `present` is `None`,
    /// renders with `Readback::None` (zero per-frame GPU→CPU pixel readback);
    /// callers can still fetch the final frame on demand via [`capture_last_frame`].
    pub keep_last_frame: bool,
    /// Record per-pass CPU and hardware GPU timestamp breakdowns via
    /// `Renderer::time_parts()` (queryable via [`refresh_timing_stats`]).
    pub time_parts: bool,
    /// Optional live `frescod` SHM window presentation target.
    pub present: AtriumPresentTarget,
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
            visbuf: false,
            auto_batch: true,
            quality_auto: false,
            target_budget_override: None,
            display_refresh_hz: None,
            keep_last_frame: true,
            time_parts: true,
            present: AtriumPresentTarget::None,
            transport: AtriumTransport::Default,
        }
    }
}

/// Per-frame telemetry and optional latest RGBA8 framebuffer produced by [`AtriumNativePlugin`].
#[derive(Resource, Debug, Clone, Default)]
pub struct AtriumFrameStats {
    pub adapter_name: String,
    pub frames_rendered: u64,
    pub frames_presented: u64,
    pub present_shared_memory: bool,
    pub window_closed: bool,
    pub last_render_us: u64,
    pub total_uploaded_bytes: u64,
    pub last_extract: ExtractStats,
    pub last_lights_left_out: u64,
    pub last_blended_left_out: u64,
    pub last_quality_decision: Option<QualityDecision>,
    /// CPU pass breakdown `[shadow, scene, copy, read]` as `(count, [p10, median, p90])` µs.
    pub cpu_parts: Option<[(usize, [u64; 3]); 4]>,
    /// Hardware GPU pass breakdown (`shadow`, `depth_prepass`, `scene_colour`, `show`) in µs.
    pub gpu_parts: Option<GpuParts>,
    /// Hardware GPU timestamp counter metadata, if supported by the executor.
    pub gpu_timestamp_info: Option<GpuTimestampInfo>,
    /// Compositor SHM hand-over timings `(count, [copy, messages, wait])` as `[p10, median, p90]` µs.
    pub present_hand_over: Option<(usize, [[u64; 3]; 3])>,
    pub last_error: Option<String>,
    pub width: u32,
    pub height: u32,
    /// Latest RGBA8 (`width * height * 4` bytes) rendered frame when `keep_last_frame = true`
    /// or after calling [`capture_last_frame`].
    pub last_shown_rgba: Option<Vec<u8>>,
}

struct NativeRendererState {
    renderer: Renderer<NativeDevice>,
    display: Option<FrescoDisplay>,
    last_present_hand_over: Option<(usize, [[u64; 3]; 3])>,
    last_present_shared_memory: bool,
    width: u32,
    height: u32,
    keep_last_frame: bool,
    auto_batch: bool,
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
                stats.gpu_timestamp_info = state.renderer.device().gpu_timestamp_info();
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

    let mut display = match &cfg.present {
        AtriumPresentTarget::None => None,
        AtriumPresentTarget::FrescoDefault { title } => Some(
            FrescoDisplay::open_default_toplevel(cfg.width, cfg.height, title)
                .map_err(|e| format!("frescod default window: {e}"))?,
        ),
        AtriumPresentTarget::FrescoSocket { socket_path, title } => Some(
            FrescoDisplay::connect_toplevel(socket_path, cfg.width, cfg.height, title)
                .map_err(|e| format!("frescod window ({}): {e}", socket_path.display()))?,
        ),
    };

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
    if let Some(hz) = cfg
        .display_refresh_hz
        .or_else(|| display.as_mut().and_then(|d| d.query_refresh_hz()))
    {
        renderer.set_display_refresh_hz(hz);
    }
    let readback = if display.is_some() || cfg.keep_last_frame {
        Readback::Shown
    } else {
        Readback::None
    };
    renderer.set_readback(readback);
    renderer.set_depth_prepass(cfg.depth_prepass);
    if cfg.visbuf {
        renderer
            .set_visbuf(true)
            .map_err(|e| format!("Renderer::set_visbuf(true): {e}"))?;
    }
    if cfg.time_parts {
        renderer.time_parts();
    }
    if let Some(budget) = cfg.target_budget_override {
        renderer.set_target_budget(budget);
    } else if cfg.quality_auto {
        let _ = renderer.set_live_quality_sync(true);
    }

    Ok(NativeRendererState {
        renderer,
        display,
        last_present_hand_over: None,
        last_present_shared_memory: false,
        width: cfg.width,
        height: cfg.height,
        keep_last_frame: cfg.keep_last_frame,
        auto_batch: cfg.auto_batch,
    })
}

/// Snapshot accumulated CPU and hardware GPU pass timings (plus compositor SHM
/// hand-over stats when presenting) into [`AtriumFrameStats`].
///
/// Called on demand (e.g. when finalizing a benchmark report) so timed frames
/// do not incur extra per-frame timing IPC round-trips.
pub fn refresh_timing_stats(world: &mut World) {
    let (cpu_parts, gpu_parts, ts_info, hand_over, shares) = {
        let Some(state) = world.get_non_send::<NativeRendererState>() else {
            return;
        };
        let (hand_over, shares) = match state.display.as_ref() {
            Some(d) => (Some(d.hand_over()), d.shares()),
            None => (state.last_present_hand_over, state.last_present_shared_memory),
        };
        (
            state.renderer.parts(),
            state.renderer.gpu_parts(),
            state.renderer.device().gpu_timestamp_info(),
            hand_over,
            shares,
        )
    };
    if let Some(mut stats) = world.get_resource_mut::<AtriumFrameStats>() {
        stats.cpu_parts = cpu_parts;
        stats.gpu_parts = gpu_parts;
        stats.gpu_timestamp_info = ts_info;
        stats.present_hand_over = hand_over;
        if shares {
            stats.present_shared_memory = true;
        }
    }
}

/// Capture the latest rendered frame's RGBA8 pixels on demand.
///
/// When [`AtriumNativeConfig::keep_last_frame`] is `false` (readback-free
/// benchmark mode), this fetches the last rendered frame from the native
/// executor once without issuing an extra GPU render pass, validates its byte
/// length, and caches it in [`AtriumFrameStats::last_shown_rgba`].
pub fn capture_last_frame(world: &mut World) -> Result<Vec<u8>, String> {
    if let Some(existing) = world
        .get_resource::<AtriumFrameStats>()
        .and_then(|s| s.last_shown_rgba.clone())
    {
        return Ok(existing);
    }
    let (width, height, bytes) = {
        let Some(mut state) = world.get_non_send_mut::<NativeRendererState>() else {
            return Err("native renderer not initialized".to_string());
        };
        let bytes = state
            .renderer
            .read_shown_last()
            .map_err(|e| format!("read_shown_last: {e}"))?;
        (state.width, state.height, bytes)
    };
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "frame extent overflow".to_string())?;
    if bytes.len() != expected {
        return Err(format!(
            "captured frame length {} != expected {expected} ({width}x{height})",
            bytes.len()
        ));
    }
    if let Some(mut stats) = world.get_resource_mut::<AtriumFrameStats>() {
        stats.last_shown_rgba = Some(bytes.clone());
    }
    Ok(bytes)
}

fn render_atrium_frame_system(world: &mut World) {
    let Some((width, height, auto_batch)) = world
        .get_non_send::<NativeRendererState>()
        .map(|s| (s.width, s.height, s.auto_batch))
    else {
        return;
    };

    let Some((snapshot, extract_stats)) =
        extract_snapshot_with_options(world, width, height, auto_batch)
    else {
        return;
    };

    let t0 = Instant::now();
    enum FrameOutcome {
        Ok {
            uploaded: u64,
            lights_out: u64,
            blended_out: u64,
            decision: QualityDecision,
            shown: Option<Vec<u8>>,
            presented: bool,
            shared_mem: bool,
            window_closed: bool,
        },
        Err(String),
    }

    let outcome = {
        let mut state = world.non_send_mut::<NativeRendererState>();
        let keep = state.keep_last_frame;
        match state.renderer.render(&snapshot) {
            Ok(frame) => {
                let decision = state.renderer.quality_decision();
                let mut presented = false;
                let mut shared_mem = false;
                let mut window_closed = false;
                let mut present_err = None;
                if let Some(disp) = state.display.as_mut() {
                    match disp.present_shown(&frame.shown) {
                        Ok(()) => {
                            presented = true;
                            shared_mem = disp.shares();
                        }
                        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                            window_closed = true;
                            // Preserve compositor SHM telemetry before dropping the display.
                            let ho = disp.hand_over();
                            let shm = disp.shares();
                            state.last_present_hand_over = Some(ho);
                            state.last_present_shared_memory = shm;
                            state.display = None;
                        }
                        Err(e) => {
                            present_err = Some(format!("frescod present: {e}"));
                        }
                    }
                }
                if let Some(msg) = present_err {
                    FrameOutcome::Err(msg)
                } else {
                    let shown = (keep && !frame.shown.is_empty()).then_some(frame.shown);
                    FrameOutcome::Ok {
                        uploaded: frame.uploaded_bytes,
                        lights_out: frame.lights_left_out,
                        blended_out: frame.blended_left_out,
                        decision,
                        shown,
                        presented,
                        shared_mem,
                        window_closed,
                    }
                }
            }
            Err(e) => FrameOutcome::Err(format!("{e}")),
        }
    };
    let elapsed_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);

    let mut request_exit = false;
    if let Some(mut stats) = world.get_resource_mut::<AtriumFrameStats>() {
        stats.last_extract = extract_stats;
        stats.last_render_us = elapsed_us;
        match outcome {
            FrameOutcome::Ok {
                uploaded,
                lights_out,
                blended_out,
                decision,
                shown,
                presented,
                shared_mem,
                window_closed,
            } => {
                stats.frames_rendered = stats.frames_rendered.saturating_add(1);
                if presented {
                    stats.frames_presented = stats.frames_presented.saturating_add(1);
                    stats.present_shared_memory = shared_mem;
                }
                if window_closed {
                    stats.window_closed = true;
                    request_exit = true;
                }
                stats.total_uploaded_bytes = stats.total_uploaded_bytes.saturating_add(uploaded);
                stats.last_lights_left_out = lights_out;
                stats.last_blended_left_out = blended_out;
                stats.last_quality_decision = Some(decision);
                stats.last_error = None;
                // Always replace (clears any prior on-demand capture when keep_last_frame == false).
                stats.last_shown_rgba = shown;
            }
            FrameOutcome::Err(msg) => {
                stats.last_error = Some(msg);
                stats.last_shown_rgba = None;
            }
        }
    }
    if request_exit {
        world.write_message(AppExit::Success);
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
