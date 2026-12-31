//! Minimal jailed native GPU executor for Atrium.
//!
//! Speaks `atrium-gpu-native-proto` over stdin/UnixStream sockets, treats every
//! client as hostile (copy-first, validate-second, strict state machine,
//! immediate session close on any error), maps validated shader binaries under
//! GPU W^X, emits GFX10.3/GFX12 PM4 directly via `atrium-rdna4-cmd`, and
//! structurally links zero Vulkan (`ash`, `atrium-vk-icd`) and zero shader
//! compiler crates.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod cache;
pub mod cpu_backend;
#[cfg(target_os = "freebsd")]
pub mod gpu_backend;
pub mod pm4;
pub mod sandbox;
pub mod session;

use std::fmt;
use std::os::unix::io::OwnedFd;

use atrium_gpu_native_proto::{
    BufferUse, CompiledShader, GpuParts, GpuTimestampInfo, PassDesc, PipelineCreateDesc,
    QualityBias, ReadbackMode, ShaderTarget, ShareFormat, ShareTarget, TargetBudget, ThermalTier,
};

/// Maximum number of per-pass timing samples retained for percentile summaries.
pub const PARTS_KEPT: usize = 65_536;

/// Target attachment selection derived from `ReadbackMode` and `pass.show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kept {
    /// Full verification mode: `[COLOUR, SHOWN, VISIBILITY]`.
    All = 0,
    /// Lean HDR scene colour only (`[COLOUR]`), followed by a `show` pass.
    Colour = 1,
    /// Lean display output only (`[SHOWN]`).
    Shown = 2,
}

impl Kept {
    /// Select which scene render targets to keep for `readback` and `showing`.
    pub const fn for_mode(readback: ReadbackMode, showing: bool) -> Self {
        match readback {
            ReadbackMode::Check => Self::All,
            ReadbackMode::Shown => {
                if showing {
                    Self::Colour
                } else {
                    Self::Shown
                }
            }
        }
    }
}

/// Fully resolved shaders and pipeline descriptor passed to a backend.
#[derive(Debug, Clone)]
pub struct ResolvedPipeline {
    /// Wire pipeline creation descriptor.
    pub desc: PipelineCreateDesc,
    /// Resolved and validated vertex shader.
    pub vertex: CompiledShader,
    /// Resolved and validated fragment shader (if any).
    pub fragment: Option<CompiledShader>,
}

/// Result of a row-striped readback operation.
#[derive(Debug, Clone)]
pub struct ReadbackStripe {
    /// Starting row index.
    pub start_row: u32,
    /// Number of rows returned.
    pub row_count: u32,
    /// Packed bytes per row in `data`.
    pub row_stride_bytes: u32,
    /// Tightly packed row-major pixel payload.
    pub data: Vec<u8>,
}

/// Result of `Backend::export_share`.
#[derive(Debug)]
pub struct ShareExport {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Row stride in bytes.
    pub stride_bytes: u32,
    /// Backing size in bytes.
    pub size_bytes: u64,
    /// Exported pixel format.
    pub format: ShareFormat,
    /// Optional read-only shared memory or GPU share file descriptor.
    pub fd: Option<OwnedFd>,
}

/// Timing and pipeline counters returned by `Backend::get_timing`.
#[derive(Debug, Clone, Copy)]
pub struct TimingSnapshot {
    /// CPU `[shadow, scene, copy, read]` microsecond `(count, [p10, median, p90])`.
    pub cpu_parts: Option<[(u64, [u64; 3]); 4]>,
    /// Hardware (or simulated) per-pass GPU microsecond summaries.
    pub gpu_parts: Option<GpuParts>,
    /// GPU timestamp counter metadata and optional calibration ratio.
    pub timestamp_info: Option<GpuTimestampInfo>,
    /// Most recent scene pass duration in microseconds.
    pub last_scene_us: Option<u64>,
    /// Total lazy pipeline variants realized so far.
    pub pipelines_made: u64,
}

/// Backend execution error (always fatal to the active wire session).
#[derive(Debug, Clone)]
pub struct BackendError {
    /// Numeric wire error code (`Response::Error.code`).
    pub code: u16,
    /// Human-readable error message (truncated safely on the wire).
    pub message: String,
}

impl BackendError {
    /// Create a backend error with an explicit wire code.
    pub fn new(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Create an invalid-resource / validation error (code 2).
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(2, message)
    }

    /// Create a runtime / hardware execution error (code 3).
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::new(3, message)
    }

    /// Create a non-fatal HMAC generation mismatch error (`ERR_HMAC_GENERATION_STALE = 5`).
    pub fn hmac_generation_stale(message: impl Into<String>) -> Self {
        Self::new(atrium_gpu_native_proto::ERR_HMAC_GENERATION_STALE, message)
    }

    /// True when this error indicates a broker-restart HMAC key generation skew
    /// that must be reported non-fatally without poisoning the live session.
    pub fn is_hmac_generation_stale(&self) -> bool {
        self.code == atrium_gpu_native_proto::ERR_HMAC_GENERATION_STALE
    }

    /// Create a non-fatal source-hash cache miss error (`ERR_SHADER_CACHE_MISS = 6`)
    /// so the client can fall back to compiling and uploading `ShaderRef::Compiled`.
    pub fn shader_cache_miss(message: impl Into<String>) -> Self {
        Self::new(atrium_gpu_native_proto::ERR_SHADER_CACHE_MISS, message)
    }

    /// True when this error indicates a `ShaderRef::CachedSource` miss that must
    /// be reported non-fatally without poisoning the live session.
    pub fn is_shader_cache_miss(&self) -> bool {
        self.code == atrium_gpu_native_proto::ERR_SHADER_CACHE_MISS
    }

    /// Create an unsupported-operation error (code 4).
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(4, message)
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "backend error ({}): {}", self.code, self.message)
    }
}

impl std::error::Error for BackendError {}

/// Result alias for backend operations.
pub type BackendResult<T> = std::result::Result<T, BackendError>;

/// Execution backend shared by `--backend gpu` (FreeBSD `'A'` ABI) and `--backend cpu`.
pub trait Backend {
    /// Target shader ISA supported by this backend.
    fn shader_target(&self) -> ShaderTarget;

    /// Capability bitmask advertised in `Response::Handshake`.
    fn caps_flags(&self, transport_supports_fdpass: bool) -> u32;

    /// Adapter name advertised in `Response::Handshake`.
    fn adapter_name(&self) -> &str;

    /// Current GPU timestamp metadata, if available.
    fn timestamp_info(&self) -> Option<GpuTimestampInfo>;

    /// Initialize framebuffer targets for the negotiated session dimensions.
    fn init_surface(&mut self, width: u32, height: u32) -> BackendResult<()>;

    /// Allocate a buffer and populate its initial bytes.
    fn create_buffer(
        &mut self,
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        data: &[u8],
    ) -> BackendResult<()>;

    /// Overwrite or stream bytes into an existing buffer at `offset`.
    fn write_buffer(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()>;

    /// Destroy a buffer and release its backing storage.
    fn destroy_buffer(&mut self, id: u32) -> BackendResult<()>;

    /// Allocate a 2D texture mip chain and write initial packed bytes.
    fn create_texture(
        &mut self,
        id: u32,
        plain: bool,
        levels: &[(u32, u32)],
        data: &[u8],
    ) -> BackendResult<()>;

    /// Upload a subsequent chunk of packed mip-chain bytes.
    fn upload_texture_chunk(&mut self, id: u32, offset: u64, data: &[u8]) -> BackendResult<()>;

    /// Register a 5-slot texture group.
    fn create_texture_group(
        &mut self,
        id: u32,
        members: [Option<u32>; atrium_gpu_native_proto::TEXTURE_GROUP_LEN],
    ) -> BackendResult<()>;

    /// Destroy a texture or texture group (cascading group references on member destroy).
    fn destroy_texture(&mut self, id: u32) -> BackendResult<()>;

    /// Allocate a square `D32Sfloat` shadow target.
    fn create_shadow_target(&mut self, id: u32, side: u32) -> BackendResult<()>;

    /// Register a pre-validated pipeline with resolved vertex/fragment shaders.
    fn load_pipeline(&mut self, id: u32, resolved: ResolvedPipeline) -> BackendResult<()>;

    /// Lazily realize pipeline variants for the current readback mode.
    fn make_ready(&mut self, pipelines: &[u32], showing: bool) -> BackendResult<u64>;

    /// Switch the active readback profile (`Check` vs `Shown`).
    fn set_readback(&mut self, mode: ReadbackMode) -> BackendResult<()>;

    /// Execute a shadow or scene (+ optional depth pre-pass + optional show) pass.
    fn render_pass(&mut self, pass: &PassDesc) -> BackendResult<(Option<u64>, u64)>;

    /// Read a row stripe from the linear `Rgba32F` `COLOUR` target.
    fn read_colour(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe>;

    /// Read a row stripe from the linear `Rg32Uint` `VISIBILITY` target.
    fn read_visibility(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe>;

    /// Read a row stripe from the linear `Rgba8Unorm` `SHOWN` target.
    fn read_shown(&mut self, start_row: u32, row_count: u32) -> BackendResult<ReadbackStripe>;

    /// Export the `SHOWN` or `COLOUR` target as a shareable read-only fd.
    fn export_share(
        &mut self,
        target: ShareTarget,
        transport_supports_fdpass: bool,
    ) -> BackendResult<ShareExport>;

    /// Enable/disable per-pass timing and optionally calibrate GPU timestamps.
    fn set_timing(
        &mut self,
        enabled: bool,
        calibrate_gpu: bool,
    ) -> BackendResult<Option<GpuTimestampInfo>>;

    /// Snapshot CPU/GPU timing statistics and pipeline counters.
    fn get_timing(&self) -> TimingSnapshot;

    /// Query the active §5 target frame budget (user bias + live thermal headroom).
    fn get_target_budget(&self) -> TargetBudget {
        TargetBudget::default()
    }

    /// Adjust the active dynamic render extent inside the pre-allocated surface
    /// without reallocating any framebuffer backing storage.
    fn set_render_scale(&mut self, render_width: u32, render_height: u32) -> BackendResult<()>;

    /// Toggle Step 1.4 Visibility Buffer + tile-classified compute shading.
    fn set_visbuf(&mut self, enabled: bool) -> BackendResult<()>;
}

/// Parse optional broker-provided target budget environment variables
/// (`ATRIUM_GPU_TARGET_FRAME_US`, `ATRIUM_GPU_QUALITY_BIAS`, `ATRIUM_GPU_THERMAL_TIER`).
///
/// Any absent, malformed, or out-of-range value falls back safely to the
/// `TargetBudget::default()` field (`0`, `QualityBias::Fixed`, `ThermalTier::Nominal`).
pub fn load_env_target_budget() -> TargetBudget {
    let mut budget = TargetBudget::default();
    if let Ok(raw) = std::env::var("ATRIUM_GPU_TARGET_FRAME_US") {
        if let Ok(us) = raw.trim().parse::<u32>() {
            if us <= 1_000_000 {
                budget.target_frame_us = us;
            }
        }
    }
    if let Ok(raw) = std::env::var("ATRIUM_GPU_QUALITY_BIAS") {
        budget.quality_bias = match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "fidelity" => QualityBias::Fidelity,
            "1" | "balanced" => QualityBias::Balanced,
            "2" | "responsive" => QualityBias::Responsive,
            "3" | "fixed" => QualityBias::Fixed,
            _ => QualityBias::Fixed,
        };
    }
    if let Ok(raw) = std::env::var("ATRIUM_GPU_THERMAL_TIER") {
        budget.thermal_tier = match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "nominal" => ThermalTier::Nominal,
            "1" | "warm" => ThermalTier::Warm,
            "2" | "throttling" => ThermalTier::Throttling,
            "3" | "critical" => ThermalTier::Critical,
            _ => ThermalTier::Nominal,
        };
    }
    budget
}

/// Convert a linear `[0, 1]` channel to an sRGB-encoded byte matching `show.frag` and `scene.frag`.
#[inline]
pub fn shown_byte(linear: f32) -> u8 {
    let c = if linear.is_finite() {
        linear.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let encoded = if c < 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.max(1e-6).powf(1.0 / 2.4) - 0.055
    };
    (encoded.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Convert linear RGB clear colour to packed little-endian `Rgba8Unorm` clear word (`a = 255`).
#[inline]
pub fn clear_shown_word(clear: [f32; 4]) -> u32 {
    u32::from_le_bytes([
        shown_byte(clear[0]),
        shown_byte(clear[1]),
        shown_byte(clear[2]),
        255,
    ])
}

/// Push a timing sample onto a bounded ring-like sample vector (`<= PARTS_KEPT`).
pub fn push_sample(samples: &mut Vec<u64>, value: u64) {
    if samples.len() >= PARTS_KEPT {
        samples.remove(0);
    }
    samples.push(value);
}

/// Compute `(count, [p10, median, p90])` from a slice of microsecond samples.
pub fn summarize_percentiles(samples: &[u64]) -> (u64, [u64; 3]) {
    if samples.is_empty() {
        return (0, [0, 0, 0]);
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let p10 = sorted[(n - 1) / 10];
    let med = sorted[(n - 1) / 2];
    let p90 = sorted[((n - 1) * 9).div_ceil(10).min(n - 1)];
    (n as u64, [p10, med, p90])
}
