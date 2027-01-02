//! Layer 3 native GPU backend (`NativeDevice: Device`), speaking the bounded
//! `atrium-gpu-native-proto` (`AGNP`) wire protocol to an isolated
//! `atrium-gpu-native-executor` process.
//!
//! Privilege separation invariants:
//! - Holds zero `/dev/atrium-gpu*` descriptors and never links any compiler
//!   crate at runtime.
//! - Resolves pre-compiled Ludus system shaders from the executor's read-only
//!   AOT catalog (`ShaderRef::SystemAot`) with zero runtime compilations.
//! - Routes non-AOT shaders (e.g., custom `STAGE_ASSET` surface stages or
//!   cut-out depth pre-pass stages) through a bounded one-shot
//!   `atrium-shader-compile --stdio` child process and sends only the verified
//!   `CompiledShader` + `ShaderManifest` to the executor.
//! - Lazily realizes per-`Kept` wire pipelines so every non-blended scene draw
//!   under `Readback::Shown` (`Kept::Shown`) agrees on `mrt_remap = [0xff, 0, 0xff, 0xff]`.
//! - Pre-validates every `Device` call locally so invalid caller inputs or
//!   unknown `destroy_*` IDs never poison the executor's strict wire session.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use atrium_gpu_native_proto::{
    decode_compile_response, encode_compile_request, read_response, spirv_words_sha256,
    vertex_attrs_for_pipeline, vertex_layout_hash, write_request, BlendMode,
    BufferUse as WireBufferUse, CompileRequest, CompileResponse, CompiledShader, DrawDesc,
    GpuParts as WireGpuParts, GpuTimestampInfo as WireGpuTimestampInfo, LightsDesc, PassDesc,
    PipelineCreateDesc, QualityBias as WireQualityBias, ReadbackMode, Request, Response, RowsDesc,
    ShaderRef, ShaderStage, ShaderTarget, ShareFormat, ShareTarget, SystemShaderId,
    TargetBudget as WireTargetBudget, ThermalTier as WireThermalTier, VertexAttrDesc,
    CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHADER_SOURCE_CACHE, CAP_SHOW, CAP_TIMESTAMPS,
    CAP_VISBUF, DEFAULT_MRT_REMAP, ERR_SHADER_CACHE_MISS, JOINTS_BLOCK, JOINT_BYTES, MAX_BUFFERS,
    MAX_BUFFER_BYTES, MAX_COMPILE_RESPONSE_BYTES, MAX_DRAWS, MAX_DRAW_CONSTANTS, MAX_EXTENT,
    MAX_FRAME_BYTES, MAX_FRAME_CONSTANTS, MAX_GROUPS, MAX_LIGHT_TABLE, MAX_MIP_LEVELS, MAX_OWNS,
    MAX_PIPELINES, MAX_POSES, MAX_SHADOW_SIDE, MAX_SHADOW_TARGETS, MAX_SPIRV_WORDS, MAX_TEXTURES,
    MAX_TEXTURE_BYTES, MAX_TEXTURE_DIM, MAX_TOTAL_BUFFER_BYTES, OWN_BYTES, PROTOCOL_VERSION,
    ROW_BYTES, SHADER_CACHE_COMPILER_VERSION,
};

use crate::device::{
    Blend, BufferId, BufferUse, Device, Draw, Error, GpuParts, GpuTimestampInfo, Pass,
    PipelineDesc, PipelineId, Readback, Result, TargetId, TextureId,
};
use crate::quality::{QualityBias, TargetBudget, ThermalTier};

/// Environment variable overriding the native GPU executor Unix socket path.
pub const NATIVE_GPU_SOCK_ENV: &str = "LUDUS_NATIVE_GPU_SOCK";
/// Compatibility alias for [`NATIVE_GPU_SOCK_ENV`].
pub const NATIVE_GPU_SOCK_ALIAS_ENV: &str = "LUDUS_NATIVE_SOCKET";
/// Environment variable specifying an explicit `atrium-gpu-native-executor` binary
/// to spawn in `--backend cpu --transport stdin` mode (host CI / dev).
pub const NATIVE_GPU_EXEC_ENV: &str = "LUDUS_NATIVE_GPU_EXEC";
/// Compatibility alias for [`NATIVE_GPU_EXEC_ENV`].
pub const NATIVE_GPU_EXEC_ALIAS_ENV: &str = "ATRIUM_GPU_NATIVE_EXECUTOR";
/// Optional AOT archive path passed as `--aot` when spawning a child executor.
pub const NATIVE_GPU_AOT_ENV: &str = "LUDUS_NATIVE_GPU_AOT";
/// Compatibility alias for [`NATIVE_GPU_AOT_ENV`].
pub const NATIVE_GPU_AOT_ALIAS_ENV: &str = "ATRIUM_GPU_NATIVE_AOT";
/// Optional target override (`gfx1036` | `gfx12`) when spawning a child executor.
pub const NATIVE_GPU_TARGET_ENV: &str = "LUDUS_NATIVE_GPU_TARGET";
/// Optional cache dir passed as `--cache-dir` when spawning a child executor.
pub const NATIVE_GPU_CACHE_DIR_ENV: &str = "LUDUS_NATIVE_GPU_CACHE_DIR";
/// Environment variable overriding the one-shot `atrium-shader-compile` binary path.
pub const SHADER_COMPILE_BIN_ENV: &str = "ATRIUM_SHADER_COMPILE_BIN";
/// Compatibility alias for [`SHADER_COMPILE_BIN_ENV`].
pub const SHADER_COMPILE_BIN_ALIAS_ENV: &str = "ATRIUM_SHADER_COMPILE";

/// Canonical per-jail door socket path mounted inside jailed apps for `aqueduct-gpu`.
///
/// The broker multiplexes `org.atrium.aqueduct.gpu-direct` (Aqueduct `0x01`) and
/// `org.atrium.aqueduct.gpu-native` (`AGNP`) on this single door socket via a
/// non-destructive 4-byte `MSG_PEEK`.
pub const DEFAULT_NATIVE_GPU_SOCK: &str = "/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock";

/// Read/write timeout on the executor Unix socket (exceeds the 70 s GPU reset holdback).
const WIRE_IO_TIMEOUT: Duration = Duration::from_secs(90);
/// Hard wall-clock timeout on a one-shot `atrium-shader-compile --stdio` invocation.
const COMPILE_TIMEOUT: Duration = Duration::from_secs(35);
/// Maximum stderr bytes retained from a one-shot compiler invocation for diagnostics.
const MAX_COMPILER_STDERR_BYTES: u64 = 4096;
/// SPIR-V magic header word (`0x07230203`).
const SPIRV_MAGIC: u32 = 0x0723_0203;
/// Lean colour-only MRT remap (`Kept::Colour`: `[COLOUR]` at MRT 0).
const MRT_REMAP_COLOUR_ONLY: [u8; 4] = [0, 0xff, 0xff, 0xff];
/// Lean shown-only MRT remap (`Kept::Shown`: `[SHOWN]` at MRT 0).
const MRT_REMAP_SHOWN_ONLY: [u8; 4] = [0xff, 0, 0xff, 0xff];

/// Configuration for spawning a child `atrium-gpu-native-executor --backend cpu --transport stdin`.
#[derive(Debug, Clone, Default)]
pub struct ExecutorSpawnConfig {
    pub executor_bin: Option<PathBuf>,
    pub compiler_bin: Option<PathBuf>,
    pub aot_path: Option<PathBuf>,
    pub target: Option<ShaderTarget>,
    pub cache_dir: Option<PathBuf>,
}

/// Metadata and optional `SCM_RIGHTS` shared-memory descriptor returned by [`NativeDevice::export_share`].
#[derive(Debug)]
pub struct ExportedShare {
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub size_bytes: u64,
    pub format: ShareFormat,
    pub fd: Option<OwnedFd>,
}

impl ExportedShare {
    /// Read the first `len` bytes from the exported share descriptor via a
    /// read-only `mmap` (supports both `memfd` and FreeBSD GPU BO `ShareFile`
    /// descriptors, which are `mmap`-only and reject `lseek`/`read`).
    pub fn read_bytes(&self, len: usize) -> Result<Vec<u8>> {
        let fd = self
            .fd
            .as_ref()
            .ok_or(Error::Invalid("ExportedShare carries no descriptor"))?;
        let req = u64::try_from(len).map_err(|_| Error::Invalid("ExportedShare length overflow"))?;
        if req > self.size_bytes {
            return Err(Error::Invalid(
                "ExportedShare read length exceeds exported size_bytes",
            ));
        }
        crate::shared::read_mapped_bytes(fd, len)
            .map_err(|e| Error::Device(format!("mmap ExportedShare failed: {e}")))
    }
}

/// Which render-pass attachment layout is active for a scene pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// `[COLOUR, SHOWN, VISIBILITY]` (`Readback::Check`).
    All = 0,
    /// `[COLOUR]` followed by a `show` pass (`Readback::Shown` + `showing`).
    Colour = 1,
    /// `[SHOWN]` alone (`Readback::Shown` without `show`).
    Shown = 2,
}

impl Kept {
    fn for_mode(readback: Readback, showing: bool) -> Self {
        match readback {
            Readback::Check => Self::All,
            Readback::Shown | Readback::None if showing => Self::Colour,
            Readback::Shown | Readback::None => Self::Shown,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LocalBuffer {
    usage: WireBufferUse,
    total_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct LocalTexture {
    plain: bool,
    total_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct LocalGroup {
    members: [Option<u32>; 5],
}

#[derive(Debug, Clone, Copy)]
struct LocalTarget {
    drawn: bool,
}

#[derive(Debug, Clone)]
struct LocalPipeline {
    vertex_stride: u32,
    uv_offset: Option<u32>,
    normal_offset: Option<u32>,
    draw_constants: u32,
    rows: bool,
    skin_offset: Option<u32>,
    blend: Option<BlendMode>,
    show: bool,
    own: bool,
    finish: bool,
    cut: bool,
    depth_only: bool,
    depth_equal: bool,
    shadow: bool,
    vertex_attrs: Vec<VertexAttrDesc>,
    vs_layout_hash: [u8; 32],
    vs_sha256: [u8; 32],
    fs_sha256: Option<[u8; 32]>,
    vs_words: Vec<u32>,
    fs_words: Option<Vec<u32>>,
    wire_ids: [Option<u32>; 3],
}

impl LocalPipeline {
    fn kept_slot_and_remap(&self, kept: Kept) -> (usize, [u8; 4]) {
        if self.shadow || self.depth_only || self.show {
            return (0, DEFAULT_MRT_REMAP);
        }
        if self.blend.is_some() {
            return match kept {
                Kept::All | Kept::Shown => (0, DEFAULT_MRT_REMAP),
                Kept::Colour => (1, MRT_REMAP_COLOUR_ONLY),
            };
        }
        match kept {
            Kept::All => (0, DEFAULT_MRT_REMAP),
            Kept::Colour => (1, MRT_REMAP_COLOUR_ONLY),
            Kept::Shown => (2, MRT_REMAP_SHOWN_ONLY),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedTiming {
    cpu_parts: Option<[(usize, [u64; 3]); 4]>,
    gpu_parts: Option<GpuParts>,
}

struct WireConn {
    stream: UnixStream,
    cached_timing: Option<CachedTiming>,
    fatal_error: Option<String>,
}

type ShaderKey = (ShaderStage, [u8; 32], [u8; 32], [u8; 4]);

/// Native GPU executor client implementing [`crate::device::Device`].
pub struct NativeDevice {
    conn: Mutex<WireConn>,
    child: Option<Child>,
    socket_path: Option<PathBuf>,
    compiler_bin: Option<PathBuf>,
    width: u32,
    height: u32,
    adapter_name: String,
    shader_target: ShaderTarget,
    caps_flags: u32,
    max_frame_bytes: usize,
    timestamp_info: Option<GpuTimestampInfo>,
    aot_index: HashMap<ShaderKey, SystemShaderId>,
    compiled_cache: HashMap<ShaderKey, (u64, CompiledShader)>,
    aot_hits: u64,
    source_cache_hits: u64,
    runtime_compiles: u64,
    buffers: HashMap<u32, LocalBuffer>,
    total_buffer_bytes: u64,
    own_count: usize,
    joints_count: usize,
    next_buffer_id: u32,
    textures: HashMap<u32, LocalTexture>,
    groups: HashMap<u32, LocalGroup>,
    total_texture_bytes: u64,
    next_texture_id: u32,
    targets: HashMap<u32, LocalTarget>,
    next_target_id: u32,
    pipelines: HashMap<u32, LocalPipeline>,
    next_local_pipeline_id: u32,
    next_wire_pipeline_id: u32,
    readback: Readback,
    read_as: Option<Readback>,
    rendered: bool,
    timing_enabled: bool,
    last_scene: Option<u64>,
    pipelines_made: u64,
}

fn env_path_or_alias(primary: &str, alias: &str) -> Option<PathBuf> {
    if let Some(v) = std::env::var_os(primary) {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    if let Some(v) = std::env::var_os(alias) {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    None
}

fn env_target_from_env() -> Result<Option<ShaderTarget>> {
    match std::env::var(NATIVE_GPU_TARGET_ENV) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::Device(format!(
            "{NATIVE_GPU_TARGET_ENV} is not valid UTF-8"
        ))),
        Ok(v) if v.is_empty() => Ok(None),
        Ok(v) => match v.as_str() {
            "gfx1036" => Ok(Some(ShaderTarget::Gfx1036)),
            "gfx12" => Ok(Some(ShaderTarget::Gfx12)),
            other => Err(Error::Device(format!(
                "invalid {NATIVE_GPU_TARGET_ENV}={other} (expected gfx1036 or gfx12)"
            ))),
        },
    }
}

fn env_nonempty_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn discover_binary(bin_name: &str, repo_crate_dir: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let sibling = exe_dir.join(bin_name);
            if sibling.is_file() {
                return sibling;
            }
            if exe_dir.file_name().is_some_and(|n| n == "deps") {
                if let Some(parent) = exe_dir.parent() {
                    let up = parent.join(bin_name);
                    if up.is_file() {
                        return up;
                    }
                }
            }
        }
    }
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for profile in ["release", "debug"] {
        let candidate = manifest_dir
            .join("..")
            .join(repo_crate_dir)
            .join("target")
            .join(profile)
            .join(bin_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    for sys_path in [
        Path::new("/usr/local/bin").join(bin_name),
        Path::new("/bin").join(bin_name),
    ] {
        if sys_path.is_file() {
            return sys_path;
        }
    }
    PathBuf::from(bin_name)
}

fn convert_wire_ts(info: WireGpuTimestampInfo) -> GpuTimestampInfo {
    GpuTimestampInfo {
        valid_bits: info.valid_bits,
        period_ns: info.period_ns,
        calibration_ratio: info.calibration_ratio,
    }
}

fn convert_wire_gpu_parts(parts: WireGpuParts) -> GpuParts {
    let conv = |(c, p): (u64, [u64; 3])| (usize::try_from(c).unwrap_or(usize::MAX), p);
    GpuParts {
        shadow: conv(parts.shadow),
        depth_prepass: conv(parts.depth_prepass),
        scene_colour: conv(parts.scene_colour),
        show: conv(parts.show),
    }
}

fn convert_wire_cpu_parts(parts: [(u64, [u64; 3]); 4]) -> [(usize, [u64; 3]); 4] {
    parts.map(|(c, p)| (usize::try_from(c).unwrap_or(usize::MAX), p))
}

fn to_wire_buffer_use(u: BufferUse) -> WireBufferUse {
    match u {
        BufferUse::Vertex => WireBufferUse::Vertex,
        BufferUse::Index => WireBufferUse::Index,
        BufferUse::Rows => WireBufferUse::Rows,
        BufferUse::Joints => WireBufferUse::Joints,
        BufferUse::Own => WireBufferUse::Own,
    }
}

fn to_wire_blend(b: Blend) -> BlendMode {
    match b {
        Blend::Add => BlendMode::Add,
        Blend::Over => BlendMode::Over,
    }
}

fn to_wire_readback(r: Readback) -> ReadbackMode {
    match r {
        Readback::Check => ReadbackMode::Check,
        Readback::Shown | Readback::None => ReadbackMode::Shown,
    }
}

fn map_proto_err(err: atrium_gpu_native_proto::ProtoError) -> Error {
    Error::Device(format!("native protocol error: {err}"))
}

impl NativeDevice {
    /// Connect to or spawn a native GPU executor using the standard environment
    /// resolution order:
    /// 1. `LUDUS_NATIVE_GPU_SOCK` (or alias `LUDUS_NATIVE_SOCKET`) -> fail-closed connect.
    /// 2. `LUDUS_NATIVE_GPU_EXEC` (or alias `ATRIUM_GPU_NATIVE_EXECUTOR`) -> fail-closed spawn.
    /// 3. [`DEFAULT_NATIVE_GPU_SOCK`] if present -> connect.
    /// 4. On FreeBSD: fail closed. On non-FreeBSD host: auto-discover and spawn
    ///    `atrium-gpu-native-executor --backend cpu --transport stdin`.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        Self::validate_extent(width, height)?;
        let compiler_bin = env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV);

        if let Some(sock) = env_path_or_alias(NATIVE_GPU_SOCK_ENV, NATIVE_GPU_SOCK_ALIAS_ENV) {
            return Self::connect_socket_with_compiler(&sock, compiler_bin, width, height);
        }

        let aot_path = env_path_or_alias(NATIVE_GPU_AOT_ENV, NATIVE_GPU_AOT_ALIAS_ENV);
        let target = env_target_from_env()?;
        let cache_dir = env_nonempty_path(NATIVE_GPU_CACHE_DIR_ENV);

        if let Some(exec_bin) = env_path_or_alias(NATIVE_GPU_EXEC_ENV, NATIVE_GPU_EXEC_ALIAS_ENV) {
            return Self::spawn_executor(
                width,
                height,
                ExecutorSpawnConfig {
                    executor_bin: Some(exec_bin),
                    compiler_bin,
                    aot_path,
                    target,
                    cache_dir,
                },
            );
        }

        let default_sock = Path::new(DEFAULT_NATIVE_GPU_SOCK);
        if default_sock.exists() {
            return Self::connect_socket_with_compiler(default_sock, compiler_bin, width, height);
        }

        #[cfg(target_os = "freebsd")]
        {
            Err(Error::Device(format!(
                "native GPU executor socket not found at {DEFAULT_NATIVE_GPU_SOCK} (and neither {NATIVE_GPU_SOCK_ENV} nor {NATIVE_GPU_EXEC_ENV} is set)"
            )))
        }

        #[cfg(not(target_os = "freebsd"))]
        {
            Self::spawn_executor(
                width,
                height,
                ExecutorSpawnConfig {
                    executor_bin: None,
                    compiler_bin,
                    aot_path,
                    target,
                    cache_dir,
                },
            )
        }
    }

    /// Connect to a listening `atrium-gpu-native-executor` or broker door socket.
    pub fn connect_socket(path: &Path, width: u32, height: u32) -> Result<Self> {
        let compiler_bin = env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV);
        Self::connect_socket_with_compiler(path, compiler_bin, width, height)
    }

    /// Connect to a Unix socket with an optional explicit `atrium-shader-compile` path.
    pub fn connect_socket_with_compiler(
        path: &Path,
        compiler_bin: Option<PathBuf>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::validate_extent(width, height)?;
        let stream = UnixStream::connect(path).map_err(|e| {
            Error::Device(format!(
                "failed to connect native GPU socket {}: {e}",
                path.display()
            ))
        })?;
        Self::from_stream_inner(
            stream,
            None,
            Some(path.to_path_buf()),
            compiler_bin,
            width,
            height,
        )
    }

    /// Wrap an already-connected executor `UnixStream`.
    pub fn from_stream(stream: UnixStream, width: u32, height: u32) -> Result<Self> {
        let compiler_bin = env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV);
        Self::from_stream_with_compiler(stream, compiler_bin, width, height)
    }

    /// Wrap an already-connected executor `UnixStream` with an explicit compiler binary.
    pub fn from_stream_with_compiler(
        stream: UnixStream,
        compiler_bin: Option<PathBuf>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        Self::validate_extent(width, height)?;
        Self::from_stream_inner(stream, None, None, compiler_bin, width, height)
    }

    /// Spawn `atrium-gpu-native-executor --backend cpu --transport stdin` over a
    /// `UnixStream::pair()` on fd 0 (enabling bidirectional `AGNP` framing and `SCM_RIGHTS`
    /// `ExportShare` fd passing).
    pub fn spawn_executor(
        width: u32,
        height: u32,
        cfg: ExecutorSpawnConfig,
    ) -> Result<Self> {
        Self::validate_extent(width, height)?;
        let bin = match cfg.executor_bin {
            Some(p) => {
                if !p.is_file() {
                    return Err(Error::Device(format!(
                        "native GPU executor binary not found: {}",
                        p.display()
                    )));
                }
                p
            }
            None => discover_binary("atrium-gpu-native-executor", "atrium-gpu-native-executor"),
        };

        let (parent_sock, child_sock) = UnixStream::pair()
            .map_err(|e| Error::Device(format!("UnixStream::pair failed: {e}")))?;

        let mut cmd = Command::new(&bin);
        cmd.arg("--backend")
            .arg("cpu")
            .arg("--transport")
            .arg("stdin");
        if let Some(ref aot) = cfg.aot_path {
            cmd.arg("--aot").arg(aot);
        }
        if let Some(target) = cfg.target {
            let t = match target {
                ShaderTarget::Gfx1036 => "gfx1036",
                ShaderTarget::Gfx12 => "gfx12",
            };
            cmd.arg("--target").arg(t);
        }
        if let Some(ref cache_dir) = cfg.cache_dir {
            cmd.arg("--cache-dir").arg(cache_dir);
        }
        cmd.stdin(Stdio::from(OwnedFd::from(child_sock)))
            .stdout(Stdio::null());

        let child = cmd.spawn().map_err(|e| {
            Error::Device(format!(
                "failed to spawn native GPU executor {}: {e}",
                bin.display()
            ))
        })?;
        drop(cmd);

        let compiler_bin = cfg.compiler_bin.or_else(|| {
            env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV)
        });
        Self::from_stream_inner(parent_sock, Some(child), None, compiler_bin, width, height)
    }

    fn validate_extent(width: u32, height: u32) -> Result<()> {
        if width == 0 || width > MAX_EXTENT || height == 0 || height > MAX_EXTENT {
            return Err(Error::Invalid("target extent"));
        }
        Ok(())
    }

    fn from_stream_inner(
        mut stream: UnixStream,
        mut child: Option<Child>,
        socket_path: Option<PathBuf>,
        compiler_bin: Option<PathBuf>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let _ = stream.set_read_timeout(Some(WIRE_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(WIRE_IO_TIMEOUT));

        let handshake_res: Result<_> = (|| {
            write_request(
                &mut stream,
                &Request::Handshake {
                    client_version: PROTOCOL_VERSION,
                    width,
                    height,
                    flags: 0,
                },
            )
            .map_err(map_proto_err)?;

            let resp = read_response(&mut stream).map_err(map_proto_err)?;
            match resp {
                Response::Handshake {
                    server_version,
                    shader_target,
                    caps_flags,
                    width: resp_w,
                    height: resp_h,
                    adapter_name,
                    timestamp_info,
                    max_frame_bytes,
                    aot_catalog,
                } => {
                    if server_version != PROTOCOL_VERSION {
                        return Err(Error::Device(format!(
                            "executor protocol version mismatch: server={server_version}, expected={PROTOCOL_VERSION}"
                        )));
                    }
                    if resp_w != width || resp_h != height {
                        return Err(Error::Device(format!(
                            "executor extent mismatch: server={resp_w}x{resp_h}, expected={width}x{height}"
                        )));
                    }
                    let max_frame = max_frame_bytes as usize;
                    if !(4096..=MAX_FRAME_BYTES).contains(&max_frame) {
                        return Err(Error::Device(format!(
                            "executor max_frame_bytes out of bounds: {max_frame_bytes}"
                        )));
                    }
                    let mut aot_index = HashMap::with_capacity(aot_catalog.len());
                    for entry in aot_catalog {
                        let key = (
                            entry.stage,
                            entry.source_spirv_sha256,
                            entry.vertex_layout_hash,
                            entry.mrt_remap,
                        );
                        aot_index.insert(key, entry.id);
                    }
                    let ts_info = if (caps_flags & CAP_TIMESTAMPS) != 0 {
                        timestamp_info.map(convert_wire_ts)
                    } else {
                        None
                    };
                    Ok((
                        adapter_name,
                        shader_target,
                        caps_flags,
                        max_frame,
                        ts_info,
                        aot_index,
                    ))
                }
                Response::Error { code, message } => Err(Error::Device(format!(
                    "executor handshake failed ({code}): {message}"
                ))),
                other => Err(Error::Device(format!(
                    "unexpected response to Handshake: {other:?}"
                ))),
            }
        })();

        match handshake_res {
            Ok((adapter_name, shader_target, caps_flags, max_frame_bytes, timestamp_info, aot_index)) => {
                Ok(Self {
                    conn: Mutex::new(WireConn {
                        stream,
                        cached_timing: None,
                        fatal_error: None,
                    }),
                    child,
                    socket_path,
                    compiler_bin,
                    width,
                    height,
                    adapter_name,
                    shader_target,
                    caps_flags,
                    max_frame_bytes,
                    timestamp_info,
                    aot_index,
                    compiled_cache: HashMap::new(),
                    aot_hits: 0,
                    source_cache_hits: 0,
                    runtime_compiles: 0,
                    buffers: HashMap::new(),
                    total_buffer_bytes: 0,
                    own_count: 0,
                    joints_count: 0,
                    next_buffer_id: 1,
                    textures: HashMap::new(),
                    groups: HashMap::new(),
                    total_texture_bytes: 0,
                    next_texture_id: 1,
                    targets: HashMap::new(),
                    next_target_id: 1,
                    pipelines: HashMap::new(),
                    next_local_pipeline_id: 1,
                    next_wire_pipeline_id: 1,
                    readback: Readback::Check,
                    read_as: None,
                    rendered: false,
                    timing_enabled: false,
                    last_scene: None,
                    pipelines_made: 0,
                })
            }
            Err(e) => {
                drop(stream);
                if let Some(ref mut ch) = child {
                    reap_child_bounded(ch);
                }
                Err(e)
            }
        }
    }

    /// Target ISA reported by the executor during handshake.
    pub fn shader_target(&self) -> ShaderTarget {
        self.shader_target
    }

    /// Capability bitmask reported by the executor during handshake (`CAP_*`).
    pub fn caps_flags(&self) -> u32 {
        self.caps_flags
    }

    /// Number of shader stage resolutions served directly from the executor's AOT catalog.
    pub fn aot_hits(&self) -> u64 {
        self.aot_hits
    }

    /// Number of shader stage resolutions served directly from the executor's warm
    /// source-hash disk/memory cache without spawning `atrium-shader-compile`.
    pub fn source_cache_hits(&self) -> u64 {
        self.source_cache_hits
    }

    /// Number of shader stage compilations performed via one-shot `atrium-shader-compile --stdio`.
    pub fn runtime_compiles(&self) -> u64 {
        self.runtime_compiles
    }

    /// Export the last rendered target as a shared descriptor via `SCM_RIGHTS`.
    pub fn export_share(&mut self, target: ShareTarget) -> Result<ExportedShare> {
        self.check_healthy()?;
        if (self.caps_flags & CAP_EXPORT_SHARE) == 0 {
            return Err(Error::Unsupported("export share"));
        }
        if !self.rendered {
            return Err(Error::Invalid("export_share before any scene render"));
        }
        if target == ShareTarget::Colour && self.read_as != Some(Readback::Check) {
            return Err(Error::Invalid("export_share colour requires Readback::Check"));
        }
        let (expected_format, bpp): (ShareFormat, u32) = match target {
            ShareTarget::Colour => (ShareFormat::Rgba32F, 16),
            ShareTarget::Shown => (ShareFormat::Rgba8Unorm, 4),
        };
        let expected_min_stride = self
            .width
            .checked_mul(bpp)
            .ok_or(Error::Invalid("export_share stride overflow"))?;

        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref why) = guard.fatal_error {
            return Err(Error::Device(why.clone()));
        }
        write_request(&mut guard.stream, &Request::ExportShare { target }).map_err(|e| {
            let msg = format!("wire write failed on ExportShare: {e}");
            guard.fatal_error = Some(msg.clone());
            guard.cached_timing = None;
            Error::Device(msg)
        })?;
        let resp = read_response(&mut guard.stream).map_err(|e| {
            let msg = format!("wire read failed on ExportShare: {e}");
            guard.fatal_error = Some(msg.clone());
            guard.cached_timing = None;
            Error::Device(msg)
        })?;
        match resp {
            Response::ExportShare {
                width,
                height,
                stride_bytes,
                size_bytes,
                format,
                has_fd,
            } => {
                let min_size_bytes = u64::from(stride_bytes).checked_mul(u64::from(height));
                let meta_ok = width == self.width
                    && height == self.height
                    && format == expected_format
                    && stride_bytes >= expected_min_stride
                    && min_size_bytes
                        .is_some_and(|min_sz| size_bytes >= min_sz && size_bytes <= MAX_TEXTURE_BYTES);
                if !meta_ok {
                    let msg = format!(
                        "malformed ExportShare metadata: got {width}x{height} format={format:?} stride={stride_bytes} size={size_bytes} (expected {}x{} format={expected_format:?} stride>={expected_min_stride})",
                        self.width, self.height
                    );
                    guard.fatal_error = Some(msg.clone());
                    guard.cached_timing = None;
                    return Err(Error::Device(msg));
                }
                let fd = if has_fd {
                    let received = atrium_gpu_native_proto::fdpass::recv_share_fd(
                        guard.stream.as_raw_fd(),
                    )
                    .map_err(|e| {
                        let msg = format!("recv_share_fd failed: {e}");
                        guard.fatal_error = Some(msg.clone());
                        guard.cached_timing = None;
                        Error::Device(msg)
                    })?;
                    Some(received)
                } else {
                    None
                };
                Ok(ExportedShare {
                    width,
                    height,
                    stride_bytes,
                    size_bytes,
                    format,
                    fd,
                })
            }
            Response::Error { code, message } => {
                let msg = format!("executor error ({code}): {message}");
                guard.fatal_error = Some(msg.clone());
                guard.cached_timing = None;
                Err(Error::Device(msg))
            }
            other => {
                let msg = format!("unexpected response to ExportShare: {other:?}");
                guard.fatal_error = Some(msg.clone());
                guard.cached_timing = None;
                Err(Error::Device(msg))
            }
        }
    }

    fn check_healthy(&self) -> Result<()> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref why) = guard.fatal_error {
            return Err(Error::Device(why.clone()));
        }
        Ok(())
    }

    fn is_poisoned(&self) -> bool {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.fatal_error.is_some()
    }

    fn set_fatal(&self, msg: String) {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.fatal_error.is_none() {
            guard.fatal_error = Some(msg);
        }
        guard.cached_timing = None;
    }

    fn send_and_recv(&mut self, req: &Request) -> Result<Response> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref why) = guard.fatal_error {
            return Err(Error::Device(why.clone()));
        }
        if let Err(e) = write_request(&mut guard.stream, req) {
            let msg = format!("native executor write failed: {e}");
            guard.fatal_error = Some(msg.clone());
            guard.cached_timing = None;
            return Err(Error::Device(msg));
        }
        match read_response(&mut guard.stream) {
            Ok(Response::Error { code, message }) => {
                let msg = format!("executor error ({code}): {message}");
                if code != atrium_gpu_native_proto::ERR_HMAC_GENERATION_STALE
                    && code != ERR_SHADER_CACHE_MISS
                {
                    guard.fatal_error = Some(msg.clone());
                    guard.cached_timing = None;
                }
                Err(Error::Device(msg))
            }
            Ok(resp) => Ok(resp),
            Err(e) => {
                let msg = format!("native executor read failed: {e}");
                guard.fatal_error = Some(msg.clone());
                guard.cached_timing = None;
                Err(Error::Device(msg))
            }
        }
    }

    fn send_load_pipeline(&mut self, req: &Request) -> Result<bool> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref why) = guard.fatal_error {
            return Err(Error::Device(why.clone()));
        }
        if let Err(e) = write_request(&mut guard.stream, req) {
            let msg = format!("native executor write failed on LoadCompiledPipeline: {e}");
            guard.fatal_error = Some(msg.clone());
            guard.cached_timing = None;
            return Err(Error::Device(msg));
        }
        match read_response(&mut guard.stream) {
            Ok(Response::Ok) => Ok(true),
            Ok(Response::Error { code, .. }) if code == ERR_SHADER_CACHE_MISS => Ok(false),
            Ok(Response::Error { code, message }) => {
                let msg = format!("executor error ({code}): {message}");
                if code != atrium_gpu_native_proto::ERR_HMAC_GENERATION_STALE {
                    guard.fatal_error = Some(msg.clone());
                    guard.cached_timing = None;
                }
                Err(Error::Device(msg))
            }
            Ok(other) => {
                let msg = format!("unexpected response to LoadCompiledPipeline: {other:?}");
                guard.fatal_error = Some(msg.clone());
                guard.cached_timing = None;
                Err(Error::Device(msg))
            }
            Err(e) => {
                let msg = format!("native executor read failed on LoadCompiledPipeline: {e}");
                guard.fatal_error = Some(msg.clone());
                guard.cached_timing = None;
                Err(Error::Device(msg))
            }
        }
    }

    fn send_expect_ok(&mut self, req: &Request, op_name: &'static str) -> Result<()> {
        match self.send_and_recv(req)? {
            Response::Ok => Ok(()),
            other => {
                let msg = format!("unexpected response to {op_name}: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn invalidate_timing_cache(&self) {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard.cached_timing = None;
    }

    fn fetch_timing_cached(&self) -> Option<CachedTiming> {
        if !self.timing_enabled {
            return None;
        }
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.fatal_error.is_some() {
            return None;
        }
        if let Some(cached) = guard.cached_timing {
            return Some(cached);
        }
        if let Err(e) = write_request(&mut guard.stream, &Request::GetTiming) {
            guard.fatal_error = Some(format!("native executor write failed on GetTiming: {e}"));
            guard.cached_timing = None;
            return None;
        }
        match read_response(&mut guard.stream) {
            Ok(Response::GetTiming {
                cpu_parts,
                gpu_parts,
                ..
            }) => {
                let snap = CachedTiming {
                    cpu_parts: cpu_parts.map(convert_wire_cpu_parts),
                    gpu_parts: gpu_parts.map(convert_wire_gpu_parts),
                };
                guard.cached_timing = Some(snap);
                Some(snap)
            }
            Ok(Response::Error { code, message }) => {
                guard.fatal_error = Some(format!("executor error ({code}) on GetTiming: {message}"));
                guard.cached_timing = None;
                None
            }
            Ok(other) => {
                guard.fatal_error = Some(format!("unexpected response to GetTiming: {other:?}"));
                guard.cached_timing = None;
                None
            }
            Err(e) => {
                guard.fatal_error = Some(format!("native executor read failed on GetTiming: {e}"));
                guard.cached_timing = None;
                None
            }
        }
    }

    fn resolve_compiler_binary(&self) -> Result<PathBuf> {
        if let Some(ref explicit) = self.compiler_bin {
            if !explicit.is_file() {
                return Err(Error::Device(format!(
                    "atrium-shader-compile binary not found at {}",
                    explicit.display()
                )));
            }
            return Ok(explicit.clone());
        }
        if let Some(env_bin) =
            env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV)
        {
            if !env_bin.is_file() {
                return Err(Error::Device(format!(
                    "atrium-shader-compile binary from env not found at {}",
                    env_bin.display()
                )));
            }
            return Ok(env_bin);
        }
        Ok(discover_binary("atrium-shader-compile", "atrium-shader-compile"))
    }

    /// Compile via the broker door (`ASCC` magic -> `org.atrium.shader-compile`)
    /// so jailed `org.atrium.ludus.worker` needs neither `fork`/`exec` nor a local
    /// compiler binary and receives a broker-HMAC-attested `CompiledShader`.
    fn compile_via_broker_door(sock_path: &Path, req_bytes: &[u8]) -> Result<(u64, CompiledShader)> {
        let mut stream = UnixStream::connect(sock_path).map_err(|e| {
            Error::Device(format!(
                "failed to connect broker door {} for shader compile: {e}",
                sock_path.display()
            ))
        })?;
        let _ = stream.set_read_timeout(Some(COMPILE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(COMPILE_TIMEOUT));

        // Write `ASCC`-framed CompileRequest on a helper thread so large SPIR-V payloads
        // cannot deadlock against the socket send/recv buffers.
        let mut writer_stream = stream.try_clone().map_err(|e| {
            Error::Device(format!("clone shader-compile door socket failed: {e}"))
        })?;
        let owned_req = req_bytes.to_vec();
        let writer = std::thread::spawn(move || -> io::Result<()> {
            writer_stream.write_all(&owned_req)?;
            writer_stream.flush()?;
            writer_stream.shutdown(std::net::Shutdown::Write)?;
            Ok(())
        });

        let cap = (MAX_COMPILE_RESPONSE_BYTES as u64).saturating_add(64);
        let mut resp_bytes = Vec::new();
        let read_res = (&mut stream).take(cap).read_to_end(&mut resp_bytes);
        let write_res = writer
            .join()
            .map_err(|_| Error::Device("shader-compile door writer panicked".into()))?;
        read_res.map_err(|e| {
            Error::Device(format!(
                "reading ASCC compile response from broker door {} failed: {e}",
                sock_path.display()
            ))
        })?;
        write_res.map_err(|e| {
            Error::Device(format!(
                "writing ASCC compile request to broker door {} failed: {e}",
                sock_path.display()
            ))
        })?;

        if resp_bytes.len() as u64 >= cap {
            return Err(Error::Device(
                "broker shader-compile response exceeded MAX_COMPILE_RESPONSE_BYTES".into(),
            ));
        }
        if resp_bytes.is_empty() {
            return Err(Error::Device(
                "broker shader-compile returned empty response".into(),
            ));
        }
        match decode_compile_response(&resp_bytes)
            .map_err(|e| Error::Device(format!("malformed broker shader-compile response: {e}")))?
        {
            CompileResponse::Ok(cs) => Ok((0, *cs)),
            CompileResponse::OkGen { key_gen, shader } => Ok((key_gen, *shader)),
            CompileResponse::Err(msg) => Err(Error::Device(format!("shader compile rejected: {msg}"))),
        }
    }

    fn compile_stage_oneshot(
        &mut self,
        stage: ShaderStage,
        vertex_attrs: &[VertexAttrDesc],
        mrt_remap: [u8; 4],
        spirv_words: &[u32],
        expected_spirv_sha256: [u8; 32],
    ) -> Result<(u64, CompiledShader)> {
        let req = CompileRequest {
            target: self.shader_target,
            stage,
            vertex_attrs: vertex_attrs.to_vec(),
            ps_primitive_id: false,
            ps_wave64: false,
            mrt_remap,
            spirv_words: spirv_words.to_vec(),
        };
        let req_bytes = encode_compile_request(&req).map_err(|e| {
            Error::Invalid(match e {
                atrium_gpu_native_proto::ProtoError::InvalidShader(_) => "invalid SPIR-V shader",
                _ => "shader compile request invalid",
            })
        })?;

        let explicit_bin = self.compiler_bin.is_some()
            || env_path_or_alias(SHADER_COMPILE_BIN_ENV, SHADER_COMPILE_BIN_ALIAS_ENV).is_some();

        let (key_gen, compiled) = if let Some(sock) = self.socket_path.as_deref().filter(|_| {
            !explicit_bin
                && (cfg!(target_os = "freebsd")
                    || !discover_binary("atrium-shader-compile", "atrium-shader-compile")
                        .is_file())
        }) {
            Self::compile_via_broker_door(sock, &req_bytes)?
        } else {
            let bin = self.resolve_compiler_binary()?;
            let mut child = Command::new(&bin)
                .arg("--stdio")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| {
                    Error::Device(format!(
                        "failed to spawn atrium-shader-compile ({}): {e}",
                        bin.display()
                    ))
                })?;

            let mut child_stdin = child.stdin.take();
            let child_stdout = child.stdout.take();
            let child_stderr = child.stderr.take();

            // Write CompileRequest (up to 2 MiB > 64 KiB pipe buffer) on a helper thread
            // so stdout/stderr reading cannot deadlock.
            let writer = std::thread::spawn(move || -> io::Result<()> {
                if let Some(mut stdin) = child_stdin.take() {
                    match stdin.write_all(&req_bytes) {
                        Ok(()) => {
                            let _ = stdin.flush();
                        }
                        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            });

            let stdout_cap = (MAX_COMPILE_RESPONSE_BYTES as u64).saturating_add(64);
            let stdout_reader = std::thread::spawn(move || -> io::Result<Vec<u8>> {
                let mut buf = Vec::new();
                if let Some(stdout) = child_stdout {
                    stdout.take(stdout_cap).read_to_end(&mut buf)?;
                }
                Ok(buf)
            });

            let stderr_reader = std::thread::spawn(move || -> Vec<u8> {
                let mut buf = Vec::new();
                if let Some(stderr) = child_stderr {
                    let _ = stderr.take(MAX_COMPILER_STDERR_BYTES).read_to_end(&mut buf);
                }
                buf
            });

            let deadline = Instant::now() + COMPILE_TIMEOUT;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break st,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            let _ = writer.join();
                            let _ = stdout_reader.join();
                            let _ = stderr_reader.join();
                            return Err(Error::Device(
                                "atrium-shader-compile timed out".into(),
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = writer.join();
                        let _ = stdout_reader.join();
                        let _ = stderr_reader.join();
                        return Err(Error::Device(format!(
                            "waiting for atrium-shader-compile failed: {e}"
                        )));
                    }
                }
            };

            let _ = writer.join();
            let stdout_bytes = stdout_reader
                .join()
                .map_err(|_| Error::Device("compiler stdout reader panicked".into()))?
                .map_err(|e| Error::Device(format!("reading compiler stdout failed: {e}")))?;
            let stderr_bytes = stderr_reader.join().unwrap_or_default();
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);

            if stdout_bytes.len() as u64 >= stdout_cap {
                return Err(Error::Device(
                    "atrium-shader-compile response exceeded MAX_COMPILE_RESPONSE_BYTES".into(),
                ));
            }

            let decoded = if stdout_bytes.is_empty() {
                None
            } else {
                Some(decode_compile_response(&stdout_bytes).map_err(|e| {
                    Error::Device(format!(
                        "malformed atrium-shader-compile response: {e} (stderr: {})",
                        stderr_text.trim()
                    ))
                })?)
            };

            if !status.success() {
                if let Some(CompileResponse::Err(msg)) = decoded {
                    return Err(Error::Device(format!("shader compile rejected: {msg}")));
                }
                return Err(Error::Device(format!(
                    "atrium-shader-compile exited with {status}: {}",
                    stderr_text.trim()
                )));
            }

            match decoded {
                Some(CompileResponse::Ok(cs)) => (0u64, *cs),
                Some(CompileResponse::OkGen { key_gen, shader }) => (key_gen, *shader),
                Some(CompileResponse::Err(msg)) => {
                    return Err(Error::Device(format!("shader compile rejected: {msg}")));
                }
                None => {
                    return Err(Error::Device(format!(
                        "atrium-shader-compile produced empty output (stderr: {})",
                        stderr_text.trim()
                    )));
                }
            }
        };

        compiled
            .validate(Some(self.shader_target))
            .map_err(|e| Error::Device(format!("compiled shader failed validation: {e}")))?;
        if compiled.manifest.stage != stage {
            return Err(Error::Device(
                "compiled shader stage mismatch".into(),
            ));
        }
        if compiled.manifest.mrt_remap != mrt_remap {
            return Err(Error::Device(
                "compiled shader mrt_remap mismatch".into(),
            ));
        }
        if compiled.manifest.source_spirv_sha256 != expected_spirv_sha256 {
            return Err(Error::Device(
                "compiled shader source_spirv_sha256 mismatch".into(),
            ));
        }
        if stage == ShaderStage::Vertex && compiled.manifest.abi.vertex_attributes != vertex_attrs {
            return Err(Error::Device(
                "compiled vertex shader attributes mismatch".into(),
            ));
        }

        self.runtime_compiles = self.runtime_compiles.saturating_add(1);
        Ok((key_gen, compiled))
    }

    fn lookup_shader_cached(
        &mut self,
        stage: ShaderStage,
        spirv_sha256: [u8; 32],
        layout_hash: [u8; 32],
        mrt_remap: [u8; 4],
    ) -> Result<bool> {
        if (self.caps_flags & CAP_SHADER_SOURCE_CACHE) == 0 || spirv_sha256 == [0u8; 32] {
            return Ok(false);
        }
        match self.send_and_recv(&Request::LookupShader {
            stage,
            source_spirv_sha256: spirv_sha256,
            vertex_layout_hash: layout_hash,
            mrt_remap,
            compiler_version: SHADER_CACHE_COMPILER_VERSION,
        })? {
            Response::LookupShader { hit } => Ok(hit),
            other => {
                let msg = format!("unexpected response to LookupShader: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn resolve_stage(
        &mut self,
        stage: ShaderStage,
        spirv_sha256: [u8; 32],
        layout_hash: [u8; 32],
        vertex_attrs: &[VertexAttrDesc],
        mrt_remap: [u8; 4],
        spirv_words: &[u32],
        allow_source_cache: bool,
    ) -> Result<ShaderRef> {
        let key: ShaderKey = (stage, spirv_sha256, layout_hash, mrt_remap);
        if let Some(&sid) = self.aot_index.get(&key) {
            self.aot_hits = self.aot_hits.saturating_add(1);
            return Ok(ShaderRef::SystemAot(sid));
        }
        let wrap = |key_gen: u64, shader: CompiledShader| -> ShaderRef {
            if key_gen != 0 {
                ShaderRef::CompiledGen {
                    key_gen,
                    shader: Box::new(shader),
                }
            } else {
                ShaderRef::Compiled(Box::new(shader))
            }
        };
        if let Some((key_gen, cached)) = self.compiled_cache.get(&key) {
            return Ok(wrap(*key_gen, cached.clone()));
        }
        if allow_source_cache
            && self.lookup_shader_cached(stage, spirv_sha256, layout_hash, mrt_remap)?
        {
            self.source_cache_hits = self.source_cache_hits.saturating_add(1);
            return Ok(ShaderRef::CachedSource {
                source_spirv_sha256: spirv_sha256,
                vertex_layout_hash: layout_hash,
                mrt_remap,
                compiler_version: SHADER_CACHE_COMPILER_VERSION,
            });
        }
        if spirv_words.is_empty() {
            return Err(Error::Device(
                "missing SPIR-V bytes for non-AOT shader".into(),
            ));
        }
        let (key_gen, compiled) = self.compile_stage_oneshot(
            stage,
            vertex_attrs,
            mrt_remap,
            spirv_words,
            spirv_sha256,
        )?;
        self.compiled_cache.insert(key, (key_gen, compiled.clone()));
        Ok(wrap(key_gen, compiled))
    }

    fn ensure_wire_pipeline(&mut self, local_id: u32, kept: Kept) -> Result<u32> {
        let lp = self
            .pipelines
            .get(&local_id)
            .ok_or(Error::Invalid("unknown pipeline"))?
            .clone();
        let (slot, mrt_remap) = lp.kept_slot_and_remap(kept);
        if let Some(existing) = lp.wire_ids[slot] {
            return Ok(existing);
        }
        if (self.next_wire_pipeline_id as usize) > MAX_PIPELINES {
            return Err(Error::Invalid("too many live pipelines"));
        }

        let wire_id = self.next_wire_pipeline_id;
        let next_wire = wire_id
            .checked_add(1)
            .ok_or(Error::Invalid("wire pipeline id overflow"))?;

        let mut allow_source_cache = true;
        loop {
            let vs_ref = self.resolve_stage(
                ShaderStage::Vertex,
                lp.vs_sha256,
                lp.vs_layout_hash,
                &lp.vertex_attrs,
                DEFAULT_MRT_REMAP,
                &lp.vs_words,
                allow_source_cache,
            )?;

            let fs_ref = match (lp.fs_sha256, lp.fs_words.as_deref()) {
                (Some(fs_hash), fs_words_opt) => {
                    // Fragment entries in the AOT catalog always hash an empty vertex attribute slice:
                    // `vertex_layout_hash(&[])` == SHA-256(""), NOT `[0u8; 32]`.
                    let empty_layout_hash = vertex_layout_hash(&[]);
                    let sr = self.resolve_stage(
                        ShaderStage::Fragment,
                        fs_hash,
                        empty_layout_hash,
                        &[],
                        mrt_remap,
                        fs_words_opt.unwrap_or(&[]),
                        allow_source_cache,
                    )?;
                    Some(sr)
                }
                (None, _) => None,
            };

            let used_cached_source = matches!(vs_ref, ShaderRef::CachedSource { .. })
                || matches!(fs_ref, Some(ShaderRef::CachedSource { .. }));

            let create_desc = PipelineCreateDesc {
                vertex: vs_ref,
                fragment: fs_ref,
                vertex_stride: lp.vertex_stride,
                uv_offset: lp.uv_offset,
                normal_offset: lp.normal_offset,
                draw_constants: lp.draw_constants,
                rows: lp.rows,
                skin_offset: lp.skin_offset,
                blend: lp.blend,
                show: lp.show,
                own: lp.own,
                finish: lp.finish,
                cut: lp.cut,
                depth_only: lp.depth_only,
                depth_equal: lp.depth_equal,
            };

            let loaded = self.send_load_pipeline(&Request::LoadCompiledPipeline {
                id: wire_id,
                desc: Box::new(create_desc),
            })?;
            if loaded {
                break;
            }
            if !allow_source_cache || !used_cached_source {
                return Err(Error::Device(
                    "executor reported ERR_SHADER_CACHE_MISS after fresh compilation".into(),
                ));
            }
            // The cached entry was evicted or invalidated between LookupShader and
            // LoadCompiledPipeline; compile once and retry on the live session.
            allow_source_cache = false;
        }

        self.next_wire_pipeline_id = next_wire;
        if let Some(entry) = self.pipelines.get_mut(&local_id) {
            entry.wire_ids[slot] = Some(wire_id);
        }
        Ok(wire_id)
    }

    fn validate_draw_local(&self, draw: &Draw, pipe: &LocalPipeline) -> Result<()> {
        let vbuf = self
            .buffers
            .get(&draw.vertices.0)
            .ok_or(Error::Invalid("unknown vertex buffer"))?;
        if vbuf.usage != WireBufferUse::Vertex {
            return Err(Error::Invalid("vertex buffer has wrong usage"));
        }
        let ibuf = self
            .buffers
            .get(&draw.indices.0)
            .ok_or(Error::Invalid("unknown index buffer"))?;
        if ibuf.usage != WireBufferUse::Index {
            return Err(Error::Invalid("index buffer has wrong usage"));
        }
        let idx_bytes = u64::from(draw.index_count)
            .checked_mul(4)
            .ok_or(Error::Invalid("index count overflow"))?;
        if idx_bytes > ibuf.total_bytes {
            return Err(Error::Invalid("index_count exceeds index buffer"));
        }
        if draw.constants.len() != pipe.draw_constants as usize {
            return Err(Error::Invalid("draw constants length mismatch"));
        }
        if let Some(tid) = draw.texture {
            if !self.textures.contains_key(&tid.0) && !self.groups.contains_key(&tid.0) {
                return Err(Error::Invalid("unknown texture or group"));
            }
        }
        if draw.rows.is_some() != pipe.rows {
            return Err(Error::Invalid("draw rows mismatch"));
        }
        if let Some(rows) = draw.rows {
            if rows.count == 0 {
                return Err(Error::Invalid("rows count must be non-zero"));
            }
            let rbuf = self
                .buffers
                .get(&rows.buffer.0)
                .ok_or(Error::Invalid("unknown rows buffer"))?;
            if rbuf.usage != WireBufferUse::Rows {
                return Err(Error::Invalid("rows buffer has wrong usage"));
            }
            let end_row = u64::from(rows.first)
                .checked_add(u64::from(rows.count))
                .ok_or(Error::Invalid("rows range overflow"))?;
            let max_rows = rbuf.total_bytes / u64::from(ROW_BYTES);
            if end_row > max_rows {
                return Err(Error::Invalid("rows range exceeds buffer"));
            }
        }
        if draw.joints.is_some() != pipe.skin_offset.is_some() {
            return Err(Error::Invalid("draw joints mismatch"));
        }
        if let Some(jid) = draw.joints {
            let jbuf = self
                .buffers
                .get(&jid.0)
                .ok_or(Error::Invalid("unknown joints buffer"))?;
            if jbuf.usage != WireBufferUse::Joints {
                return Err(Error::Invalid("joints buffer has wrong usage"));
            }
        }
        let needs_own = pipe.own || pipe.finish;
        if draw.own.is_some() != needs_own {
            return Err(Error::Invalid("draw own buffer mismatch"));
        }
        if let Some(oid) = draw.own {
            let obuf = self
                .buffers
                .get(&oid.0)
                .ok_or(Error::Invalid("unknown own buffer"))?;
            if obuf.usage != WireBufferUse::Own {
                return Err(Error::Invalid("own buffer has wrong usage"));
            }
        }
        Ok(())
    }

    fn validate_pass_local(&self, pass: &Pass<'_>) -> Result<()> {
        if !pass.clear.iter().all(|c| c.is_finite()) {
            return Err(Error::Invalid("clear colour must be finite"));
        }
        let total_draws = pass
            .draws
            .len()
            .checked_add(pass.depth_prepass.len())
            .ok_or(Error::Invalid("draw count overflow"))?;
        if total_draws > MAX_DRAWS {
            return Err(Error::Invalid("too many draws in pass"));
        }
        let pass_pipe = self
            .pipelines
            .get(&pass.pipeline.0)
            .ok_or(Error::Invalid("unknown pass pipeline"))?;
        if pass_pipe.show || pass_pipe.depth_only {
            return Err(Error::Invalid("pass pipeline cannot be show or depth_only"));
        }
        let shadow_target = self
            .targets
            .get(&pass.shadow.0)
            .ok_or(Error::Invalid("unknown shadow target"))?;

        if pass_pipe.shadow {
            if !pass.frame_constants.is_empty()
                || pass.show.is_some()
                || pass.lights.is_some()
                || pass.far_shadows != [None, None]
                || !pass.depth_prepass.is_empty()
            {
                return Err(Error::Invalid(
                    "shadow pass cannot have frame constants, show, lights, far_shadows, or depth_prepass",
                ));
            }
        } else {
            if !shadow_target.drawn {
                return Err(Error::Invalid("scene pass samples undrawn shadow target"));
            }
            if pass.frame_constants.len() > MAX_FRAME_CONSTANTS {
                return Err(Error::Invalid("frame constants exceed limit"));
            }
            if let Some(lights) = &pass.lights {
                if lights.table.len() > MAX_LIGHT_TABLE {
                    return Err(Error::Invalid("light table exceeds limit"));
                }
                let cells = self
                    .textures
                    .get(&lights.cells.0)
                    .ok_or(Error::Invalid("unknown lights.cells texture"))?;
                if !cells.plain {
                    return Err(Error::Invalid("lights.cells must be a plain texture"));
                }
                for spot in lights.shadows.iter().flatten() {
                    let t = self
                        .targets
                        .get(&spot.0)
                        .ok_or(Error::Invalid("unknown spot shadow target"))?;
                    if !t.drawn {
                        return Err(Error::Invalid("undrawn spot shadow target"));
                    }
                }
            }
            for far in pass.far_shadows.iter().flatten() {
                let t = self
                    .targets
                    .get(&far.0)
                    .ok_or(Error::Invalid("unknown far shadow target"))?;
                if !t.drawn {
                    return Err(Error::Invalid("undrawn far shadow target"));
                }
            }
        }

        for draw in pass.depth_prepass {
            let pid = draw
                .pipeline
                .ok_or(Error::Invalid("depth_prepass draw requires explicit pipeline"))?;
            let eff = self
                .pipelines
                .get(&pid.0)
                .ok_or(Error::Invalid("unknown depth_prepass pipeline"))?;
            if !eff.depth_only {
                return Err(Error::Invalid("depth_prepass draw must use depth_only pipeline"));
            }
            self.validate_draw_local(draw, eff)?;
        }

        for draw in pass.draws {
            let eff = match draw.pipeline {
                Some(pid) => self
                    .pipelines
                    .get(&pid.0)
                    .ok_or(Error::Invalid("unknown draw pipeline"))?,
                None => pass_pipe,
            };
            if eff.show || eff.depth_only || eff.shadow != pass_pipe.shadow {
                return Err(Error::Invalid("draw pipeline incompatible with pass"));
            }
            self.validate_draw_local(draw, eff)?;
        }

        if let Some(show_draw) = pass.show {
            if (self.caps_flags & CAP_SHOW) == 0 {
                return Err(Error::Unsupported("sampling the colour target"));
            }
            let pid = show_draw
                .pipeline
                .ok_or(Error::Invalid("show draw requires explicit pipeline"))?;
            let eff = self
                .pipelines
                .get(&pid.0)
                .ok_or(Error::Invalid("unknown show pipeline"))?;
            if !eff.show {
                return Err(Error::Invalid("show draw must use show pipeline"));
            }
            if show_draw.rows.is_some() || show_draw.joints.is_some() || show_draw.own.is_some() {
                return Err(Error::Invalid("show draw cannot bind rows, joints, or own"));
            }
            self.validate_draw_local(show_draw, eff)?;
        }

        Ok(())
    }

    fn to_draw_desc(&self, draw: &Draw, wire_pipeline: Option<u32>) -> DrawDesc {
        DrawDesc {
            vertices: draw.vertices.0,
            indices: draw.indices.0,
            index_count: draw.index_count,
            constants: draw.constants.clone(),
            texture: draw.texture.map(|t| t.0),
            pipeline: wire_pipeline,
            rows: draw.rows.map(|r| RowsDesc {
                buffer: r.buffer.0,
                first: r.first,
                count: r.count,
            }),
            joints: draw.joints.map(|j| j.0),
            own: draw.own.map(|o| o.0),
        }
    }

    fn read_striped_rows(&mut self, kind: ReadbackKind) -> Result<Vec<u8>> {
        let row_bytes = (self.width as usize)
            .checked_mul(kind.bpp())
            .ok_or(Error::Invalid("row byte size overflow"))?;
        let total_bytes = row_bytes
            .checked_mul(self.height as usize)
            .ok_or(Error::Invalid("image byte size overflow"))?;
        let max_payload = self.max_frame_bytes.saturating_sub(64).max(row_bytes);
        let rows_per_stripe = u32::try_from((max_payload / row_bytes).max(1)).unwrap_or(1);

        let mut out = Vec::with_capacity(total_bytes);
        let mut start_row = 0u32;
        while start_row < self.height {
            let remaining = self.height - start_row;
            let row_count = remaining.min(rows_per_stripe);
            let req = kind.make_request(start_row, row_count);
            let resp = self.send_and_recv(&req)?;
            let (got_start, got_count, got_stride, data) = match kind.extract_response(resp) {
                Ok(parts) => parts,
                Err(other) => {
                    let msg = format!("unexpected response to {kind:?} readback: {other:?}");
                    self.set_fatal(msg.clone());
                    return Err(Error::Device(msg));
                }
            };
            let expected_len = row_bytes
                .checked_mul(row_count as usize)
                .ok_or(Error::Invalid("stripe byte length overflow"))?;
            if got_start != start_row
                || got_count != row_count
                || got_stride as usize != row_bytes
                || data.len() != expected_len
            {
                let msg = format!(
                    "malformed readback stripe: got start={got_start} count={got_count} stride={got_stride} len={} (expected start={start_row} count={row_count} stride={row_bytes} len={expected_len})",
                    data.len()
                );
                self.set_fatal(msg.clone());
                return Err(Error::Device(msg));
            }
            out.extend_from_slice(&data);
            start_row += row_count;
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadbackKind {
    Colour,
    Visibility,
    Shown,
}

impl ReadbackKind {
    fn bpp(self) -> usize {
        match self {
            Self::Colour => 16,
            Self::Visibility => 8,
            Self::Shown => 4,
        }
    }

    fn make_request(self, start_row: u32, row_count: u32) -> Request {
        match self {
            Self::Colour => Request::ReadColour {
                start_row,
                row_count,
            },
            Self::Visibility => Request::ReadVisibility {
                start_row,
                row_count,
            },
            Self::Shown => Request::ReadShown {
                start_row,
                row_count,
            },
        }
    }

    fn extract_response(
        self,
        resp: Response,
    ) -> std::result::Result<(u32, u32, u32, Vec<u8>), Response> {
        match (self, resp) {
            (
                Self::Colour,
                Response::ReadColour {
                    start_row,
                    row_count,
                    row_stride_bytes,
                    data,
                },
            )
            | (
                Self::Visibility,
                Response::ReadVisibility {
                    start_row,
                    row_count,
                    row_stride_bytes,
                    data,
                },
            )
            | (
                Self::Shown,
                Response::ReadShown {
                    start_row,
                    row_count,
                    row_stride_bytes,
                    data,
                },
            ) => Ok((start_row, row_count, row_stride_bytes, data)),
            (_, other) => Err(other),
        }
    }
}

impl Device for NativeDevice {
    fn name(&self) -> String {
        self.adapter_name.clone()
    }

    fn extent(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn create_buffer(&mut self, usage: BufferUse, bytes: &[u8]) -> Result<BufferId> {
        self.check_healthy()?;
        if bytes.is_empty() {
            return Err(Error::Invalid("empty buffer"));
        }
        let total_bytes = bytes.len() as u64;
        if total_bytes > MAX_BUFFER_BYTES {
            return Err(Error::Invalid("buffer exceeds MAX_BUFFER_BYTES"));
        }
        if self.buffers.len() >= MAX_BUFFERS {
            return Err(Error::Invalid("too many live buffers"));
        }
        let new_total = self
            .total_buffer_bytes
            .checked_add(total_bytes)
            .ok_or(Error::Invalid("total buffer bytes overflow"))?;
        if new_total > MAX_TOTAL_BUFFER_BYTES {
            return Err(Error::Invalid("total buffer bytes exceed cap"));
        }
        let wire_usage = to_wire_buffer_use(usage);
        match wire_usage {
            WireBufferUse::Own => {
                if total_bytes != u64::from(OWN_BYTES) {
                    return Err(Error::Invalid("own buffer must be 64 bytes"));
                }
                if self.own_count >= MAX_OWNS {
                    return Err(Error::Invalid("too many live own buffers"));
                }
            }
            WireBufferUse::Rows => {
                if !total_bytes.is_multiple_of(u64::from(ROW_BYTES)) {
                    return Err(Error::Invalid("rows buffer not a multiple of ROW_BYTES"));
                }
            }
            WireBufferUse::Joints => {
                if !total_bytes.is_multiple_of(u64::from(JOINT_BYTES)) || total_bytes > JOINTS_BLOCK
                {
                    return Err(Error::Invalid("invalid joints buffer size"));
                }
                if self.joints_count >= MAX_POSES {
                    return Err(Error::Invalid("too many live joints buffers"));
                }
            }
            WireBufferUse::Vertex | WireBufferUse::Index => {}
        }

        let id = self.next_buffer_id;
        let next_id = id
            .checked_add(1)
            .ok_or(Error::Invalid("buffer id overflow"))?;

        let max_chunk = self.max_frame_bytes.saturating_sub(64).max(1);
        let first_len = bytes.len().min(max_chunk);
        let first_slice = &bytes[..first_len];

        self.send_expect_ok(
            &Request::CreateBuffer {
                id,
                usage: wire_usage,
                total_bytes,
                data: first_slice.to_vec(),
            },
            "CreateBuffer",
        )?;

        let mut offset = first_len;
        while offset < bytes.len() {
            let end = (offset + max_chunk).min(bytes.len());
            self.send_expect_ok(
                &Request::WriteBuffer {
                    id,
                    offset: offset as u64,
                    data: bytes[offset..end].to_vec(),
                },
                "chunked WriteBuffer",
            )?;
            offset = end;
        }

        self.next_buffer_id = next_id;
        self.total_buffer_bytes = new_total;
        if wire_usage == WireBufferUse::Own {
            self.own_count += 1;
        } else if wire_usage == WireBufferUse::Joints {
            self.joints_count += 1;
        }
        self.buffers.insert(
            id,
            LocalBuffer {
                usage: wire_usage,
                total_bytes,
            },
        );
        Ok(BufferId(id))
    }

    fn write_buffer(&mut self, buffer: BufferId, offset: u64, bytes: &[u8]) -> Result<()> {
        self.check_healthy()?;
        if bytes.is_empty() {
            return Err(Error::Invalid("empty write_buffer"));
        }
        let meta = self
            .buffers
            .get(&buffer.0)
            .copied()
            .ok_or(Error::Invalid("unknown buffer"))?;
        if !matches!(
            meta.usage,
            WireBufferUse::Rows | WireBufferUse::Joints | WireBufferUse::Own
        ) {
            return Err(Error::Invalid(
                "write_buffer only allowed on rows, joints, or own buffers",
            ));
        }
        let end = offset
            .checked_add(bytes.len() as u64)
            .ok_or(Error::Invalid("write_buffer offset overflow"))?;
        if end > meta.total_bytes {
            return Err(Error::Invalid("write_buffer range exceeds buffer"));
        }

        let max_chunk = self.max_frame_bytes.saturating_sub(64).max(1);
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            let chunk_end = (cursor + max_chunk).min(bytes.len());
            let chunk_offset = offset + (cursor as u64);
            self.send_expect_ok(
                &Request::WriteBuffer {
                    id: buffer.0,
                    offset: chunk_offset,
                    data: bytes[cursor..chunk_end].to_vec(),
                },
                "WriteBuffer",
            )?;
            cursor = chunk_end;
        }
        Ok(())
    }

    fn destroy_buffer(&mut self, buffer: BufferId) {
        let Some(meta) = self.buffers.remove(&buffer.0) else {
            return;
        };
        self.total_buffer_bytes = self.total_buffer_bytes.saturating_sub(meta.total_bytes);
        if meta.usage == WireBufferUse::Own {
            self.own_count = self.own_count.saturating_sub(1);
        } else if meta.usage == WireBufferUse::Joints {
            self.joints_count = self.joints_count.saturating_sub(1);
        }
        if self.is_poisoned() {
            return;
        }
        let _ = self.send_expect_ok(&Request::DestroyBuffer { id: buffer.0 }, "DestroyBuffer");
    }

    fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId> {
        self.check_healthy()?;
        if (desc.draw_constants == 0 && !desc.show)
            || (desc.draw_constants as usize) > MAX_DRAW_CONSTANTS
            || desc.draw_constants % 4 != 0
        {
            return Err(Error::Invalid("pipeline draw_constants"));
        }
        if desc.vertex.is_empty()
            || desc.vertex.len() > MAX_SPIRV_WORDS
            || desc.vertex[0] != SPIRV_MAGIC
        {
            return Err(Error::Invalid("invalid vertex SPIR-V"));
        }
        if let Some(frag) = desc.fragment {
            if frag.is_empty() || frag.len() > MAX_SPIRV_WORDS || frag[0] != SPIRV_MAGIC {
                return Err(Error::Invalid("invalid fragment SPIR-V"));
            }
        }

        let vertex_attrs = vertex_attrs_for_pipeline(
            desc.vertex_stride,
            desc.uv_offset,
            desc.normal_offset,
            desc.rows,
            desc.skin,
        )
        .map_err(|_| Error::Invalid("invalid vertex layout"))?;

        if desc.depth_only && desc.depth_equal {
            return Err(Error::Invalid("depth_only and depth_equal"));
        }
        if desc.depth_only
            && (desc.show || desc.blend.is_some() || desc.own || desc.depth_equal)
        {
            return Err(Error::Invalid("depth_only incompatible flags"));
        }
        if desc.depth_only && desc.fragment.is_some() && !desc.cut {
            return Err(Error::Invalid("depth_only fragment requires cut"));
        }
        if desc.depth_only && desc.finish && !desc.cut {
            return Err(Error::Invalid("depth_only finish requires cut"));
        }
        let shadow = !desc.depth_only && (desc.fragment.is_none() || desc.cut);
        if desc.depth_equal && (desc.depth_only || shadow || desc.show || desc.blend.is_some()) {
            return Err(Error::Invalid("depth_equal incompatible flags"));
        }
        if shadow
            && (desc.blend.is_some() || desc.show || desc.own || desc.finish || desc.depth_equal)
        {
            return Err(Error::Invalid("shadow pipeline incompatible flags"));
        }
        if desc.cut && (desc.fragment.is_none() || desc.uv_offset.is_none()) {
            return Err(Error::Invalid("cut pipeline requires fragment and uv_offset"));
        }
        if desc.show {
            if (self.caps_flags & CAP_SHOW) == 0 {
                return Err(Error::Unsupported("sampling the colour target"));
            }
            if desc.fragment.is_none()
                || desc.rows
                || desc.skin.is_some()
                || desc.blend.is_some()
                || desc.own
                || desc.finish
                || desc.cut
                || desc.depth_only
                || desc.depth_equal
            {
                return Err(Error::Invalid("show pipeline incompatible flags"));
            }
        }
        if desc.own
            && (desc.fragment.is_none()
                || desc.rows
                || desc.skin.is_some()
                || desc.blend.is_some()
                || desc.show
                || desc.finish
                || desc.depth_only)
        {
            return Err(Error::Invalid("own pipeline incompatible flags"));
        }
        if desc.finish
            && (desc.fragment.is_none()
                || desc.own
                || desc.show
                || (desc.depth_only && !desc.cut))
        {
            return Err(Error::Invalid("finish pipeline incompatible flags"));
        }

        let vs_layout_hash = vertex_layout_hash(&vertex_attrs);
        let vs_sha256 = spirv_words_sha256(desc.vertex);
        let fs_sha256 = desc.fragment.map(spirv_words_sha256);

        let local_id = self.next_local_pipeline_id;
        let next_local = local_id
            .checked_add(1)
            .ok_or(Error::Invalid("pipeline id overflow"))?;

        let wire_blend = desc.blend.map(to_wire_blend);
        let vs_in_aot = self.aot_index.contains_key(&(
            ShaderStage::Vertex,
            vs_sha256,
            vs_layout_hash,
            DEFAULT_MRT_REMAP,
        ));

        let empty_layout_hash = vertex_layout_hash(&[]);
        let fs_needed_remaps: &[[u8; 4]] = if shadow || desc.depth_only || desc.show {
            &[DEFAULT_MRT_REMAP]
        } else if wire_blend.is_some() {
            &[DEFAULT_MRT_REMAP, MRT_REMAP_COLOUR_ONLY]
        } else {
            &[DEFAULT_MRT_REMAP, MRT_REMAP_COLOUR_ONLY, MRT_REMAP_SHOWN_ONLY]
        };
        let fs_all_in_aot = fs_sha256.is_none_or(|fh| {
            fs_needed_remaps.iter().all(|&remap| {
                self.aot_index
                    .contains_key(&(ShaderStage::Fragment, fh, empty_layout_hash, remap))
            })
        });

        let lp = LocalPipeline {
            vertex_stride: desc.vertex_stride,
            uv_offset: desc.uv_offset,
            normal_offset: desc.normal_offset,
            draw_constants: desc.draw_constants,
            rows: desc.rows,
            skin_offset: desc.skin,
            blend: wire_blend,
            show: desc.show,
            own: desc.own,
            finish: desc.finish,
            cut: desc.cut,
            depth_only: desc.depth_only,
            depth_equal: desc.depth_equal,
            shadow,
            vertex_attrs,
            vs_layout_hash,
            vs_sha256,
            fs_sha256,
            vs_words: if vs_in_aot { Vec::new() } else { desc.vertex.to_vec() },
            fs_words: match desc.fragment {
                Some(_) if fs_all_in_aot => Some(Vec::new()),
                Some(f) => Some(f.to_vec()),
                None => None,
            },
            wire_ids: [None; 3],
        };

        self.next_local_pipeline_id = next_local;
        self.pipelines.insert(local_id, lp);
        Ok(PipelineId(local_id))
    }

    fn create_texture(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<TextureId> {
        self.create_texture_levels(false, &[(width, height, rgba)])
    }

    fn create_texture_plain(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<TextureId> {
        self.create_texture_levels(true, &[(width, height, rgba)])
    }

    fn create_texture_levels(
        &mut self,
        plain: bool,
        levels: &[(u32, u32, &[u8])],
    ) -> Result<TextureId> {
        self.check_healthy()?;
        if levels.is_empty() || levels.len() > MAX_MIP_LEVELS {
            return Err(Error::Invalid("invalid mip level count"));
        }
        if self.textures.len() >= MAX_TEXTURES {
            return Err(Error::Invalid("too many live textures"));
        }
        let (w0, h0, _) = levels[0];
        if w0 == 0 || w0 > MAX_TEXTURE_DIM || h0 == 0 || h0 > MAX_TEXTURE_DIM {
            return Err(Error::Invalid("invalid texture dimensions"));
        }
        let max_chain = (32 - w0.max(h0).leading_zeros()) as usize;
        if levels.len() > max_chain {
            return Err(Error::Invalid("too many mip levels for base dimensions"));
        }

        let mut expected_w = w0;
        let mut expected_h = h0;
        let mut dims = Vec::with_capacity(levels.len());
        let mut total_bytes: u64 = 0;
        for &(lw, lh, data) in levels {
            if lw != expected_w || lh != expected_h {
                return Err(Error::Invalid("mip levels do not follow halving chain"));
            }
            let level_bytes = u64::from(lw)
                .checked_mul(u64::from(lh))
                .and_then(|px| px.checked_mul(4))
                .ok_or(Error::Invalid("texture byte size overflow"))?;
            if data.len() as u64 != level_bytes {
                return Err(Error::Invalid("texture slice length mismatch"));
            }
            total_bytes = total_bytes
                .checked_add(level_bytes)
                .ok_or(Error::Invalid("texture total byte size overflow"))?;
            dims.push((lw, lh));
            expected_w = (expected_w / 2).max(1);
            expected_h = (expected_h / 2).max(1);
        }
        let new_total = self
            .total_texture_bytes
            .checked_add(total_bytes)
            .ok_or(Error::Invalid("total texture bytes overflow"))?;
        if new_total > MAX_TEXTURE_BYTES {
            return Err(Error::Invalid("total texture bytes exceed cap"));
        }

        let id = self.next_texture_id;
        let next_id = id
            .checked_add(1)
            .ok_or(Error::Invalid("texture id overflow"))?;

        let max_chunk = self.max_frame_bytes.saturating_sub(256).max(1);
        if levels.len() == 1 && levels[0].2.len() <= max_chunk {
            self.send_expect_ok(
                &Request::CreateTexture {
                    id,
                    plain,
                    levels: dims,
                    data: levels[0].2.to_vec(),
                },
                "CreateTexture",
            )?;
        } else {
            let mut packed = Vec::with_capacity(
                usize::try_from(total_bytes).map_err(|_| Error::Invalid("texture too large"))?,
            );
            for &(_, _, data) in levels {
                packed.extend_from_slice(data);
            }

            let first_len = packed.len().min(max_chunk);
            self.send_expect_ok(
                &Request::CreateTexture {
                    id,
                    plain,
                    levels: dims,
                    data: packed[..first_len].to_vec(),
                },
                "CreateTexture",
            )?;

            let mut offset = first_len;
            while offset < packed.len() {
                let end = (offset + max_chunk).min(packed.len());
                self.send_expect_ok(
                    &Request::UploadTextureChunk {
                        id,
                        offset: offset as u64,
                        data: packed[offset..end].to_vec(),
                    },
                    "UploadTextureChunk",
                )?;
                offset = end;
            }
        }

        self.next_texture_id = next_id;
        self.total_texture_bytes = new_total;
        self.textures
            .insert(id, LocalTexture { plain, total_bytes });
        Ok(TextureId(id))
    }

    fn create_texture_group(&mut self, members: [Option<TextureId>; 5]) -> Result<TextureId> {
        self.check_healthy()?;
        if self.groups.len() >= MAX_GROUPS {
            return Err(Error::Invalid("too many live texture groups"));
        }
        let mut wire_members = [None; 5];
        for (slot, maybe_tid) in members.iter().enumerate() {
            if let Some(tid) = *maybe_tid {
                let tex = self
                    .textures
                    .get(&tid.0)
                    .ok_or(Error::Invalid("unknown texture in group"))?;
                let expected_plain = (1..=3).contains(&slot);
                if tex.plain != expected_plain {
                    return Err(Error::Invalid("texture group plain/sRGB mismatch"));
                }
                wire_members[slot] = Some(tid.0);
            }
        }

        let id = self.next_texture_id;
        let next_id = id
            .checked_add(1)
            .ok_or(Error::Invalid("texture group id overflow"))?;

        self.send_expect_ok(
            &Request::CreateTextureGroup {
                id,
                members: wire_members,
            },
            "CreateTextureGroup",
        )?;

        self.next_texture_id = next_id;
        self.groups.insert(
            id,
            LocalGroup {
                members: wire_members,
            },
        );
        Ok(TextureId(id))
    }

    fn destroy_texture(&mut self, texture: TextureId) {
        let removed = if let Some(tex) = self.textures.remove(&texture.0) {
            self.total_texture_bytes = self.total_texture_bytes.saturating_sub(tex.total_bytes);
            self.groups
                .retain(|_, g| !g.members.contains(&Some(texture.0)));
            true
        } else {
            self.groups.remove(&texture.0).is_some()
        };
        if !removed || self.is_poisoned() {
            return;
        }
        let _ = self.send_expect_ok(&Request::DestroyTexture { id: texture.0 }, "DestroyTexture");
    }

    fn create_shadow_target(&mut self, side: u32) -> Result<TargetId> {
        self.check_healthy()?;
        if side == 0 || side > MAX_SHADOW_SIDE {
            return Err(Error::Invalid("invalid shadow target side"));
        }
        if self.targets.len() >= MAX_SHADOW_TARGETS {
            return Err(Error::Invalid("too many live shadow targets"));
        }
        let id = self.next_target_id;
        let next_id = id
            .checked_add(1)
            .ok_or(Error::Invalid("shadow target id overflow"))?;

        self.send_expect_ok(
            &Request::CreateShadowTarget { id, side },
            "CreateShadowTarget",
        )?;

        self.next_target_id = next_id;
        self.targets.insert(id, LocalTarget { drawn: false });
        Ok(TargetId(id))
    }

    fn render(&mut self, pass: &Pass<'_>) -> Result<()> {
        self.check_healthy()?;
        self.validate_pass_local(pass)?;

        let is_shadow = self
            .pipelines
            .get(&pass.pipeline.0)
            .is_some_and(|p| p.shadow);
        let kept = Kept::for_mode(self.readback, pass.show.is_some());

        let wire_pass_pipe = self.ensure_wire_pipeline(pass.pipeline.0, kept)?;

        let mut wire_prepass = Vec::with_capacity(pass.depth_prepass.len());
        for d in pass.depth_prepass {
            let pid = d.pipeline.ok_or(Error::Invalid("depth_prepass pipeline"))?;
            let wire_pid = self.ensure_wire_pipeline(pid.0, Kept::All)?;
            wire_prepass.push(self.to_draw_desc(d, Some(wire_pid)));
        }

        let mut wire_draws = Vec::with_capacity(pass.draws.len());
        for d in pass.draws {
            let wire_pid = match d.pipeline {
                Some(pid) => Some(self.ensure_wire_pipeline(pid.0, kept)?),
                None => None,
            };
            wire_draws.push(self.to_draw_desc(d, wire_pid));
        }

        let wire_show = match pass.show {
            Some(sd) => {
                let pid = sd.pipeline.ok_or(Error::Invalid("show pipeline"))?;
                let wire_pid = self.ensure_wire_pipeline(pid.0, Kept::All)?;
                Some(Box::new(self.to_draw_desc(sd, Some(wire_pid))))
            }
            None => None,
        };

        let wire_lights = pass.lights.map(|l| LightsDesc {
            table: l.table.to_vec(),
            cells: l.cells.0,
            shadows: l.shadows.map(|s| s.map(|t| t.0)),
        });

        let pass_desc = PassDesc {
            pipeline: wire_pass_pipe,
            shadow: pass.shadow.0,
            clear: pass.clear,
            frame_constants: pass.frame_constants.to_vec(),
            depth_prepass: wire_prepass,
            draws: wire_draws,
            show: wire_show,
            lights: wire_lights,
            far_shadows: pass.far_shadows.map(|s| s.map(|t| t.0)),
        };

        let resp = self.send_and_recv(&Request::RenderPass {
            pass: Box::new(pass_desc),
        })?;
        match resp {
            Response::RenderPass {
                last_scene_us,
                pipelines_made,
            } => {
                self.pipelines_made = pipelines_made;
                if is_shadow {
                    if let Some(t) = self.targets.get_mut(&pass.shadow.0) {
                        t.drawn = true;
                    }
                } else {
                    self.rendered = true;
                    self.read_as = Some(self.readback);
                    self.last_scene = last_scene_us;
                }
                self.invalidate_timing_cache();
                Ok(())
            }
            other => {
                let msg = format!("unexpected response to RenderPass: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
        self.check_healthy()?;
        if !self.rendered || self.read_as != Some(Readback::Check) {
            return Err(Error::Invalid(
                "read_colour requires a scene render in Readback::Check mode",
            ));
        }
        let raw = self.read_striped_rows(ReadbackKind::Colour)?;
        let (chunks, _) = raw.as_chunks::<16>();
        let mut out = Vec::with_capacity(chunks.len());
        for px in chunks {
            let r = f32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let g = f32::from_le_bytes([px[4], px[5], px[6], px[7]]);
            let b = f32::from_le_bytes([px[8], px[9], px[10], px[11]]);
            let a = f32::from_le_bytes([px[12], px[13], px[14], px[15]]);
            out.push([r, g, b, a]);
        }
        self.invalidate_timing_cache();
        Ok(out)
    }

    fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
        self.check_healthy()?;
        if !self.rendered || self.read_as != Some(Readback::Check) {
            return Err(Error::Invalid(
                "read_visibility requires a scene render in Readback::Check mode",
            ));
        }
        let raw = self.read_striped_rows(ReadbackKind::Visibility)?;
        let (chunks, _) = raw.as_chunks::<8>();
        let mut out = Vec::with_capacity(chunks.len());
        for px in chunks {
            let w0 = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            let w1 = u32::from_le_bytes([px[4], px[5], px[6], px[7]]);
            out.push([w0, w1]);
        }
        self.invalidate_timing_cache();
        Ok(out)
    }

    fn read_shown(&mut self, out: &mut Vec<u8>) -> Result<()> {
        self.check_healthy()?;
        if !self.rendered {
            return Err(Error::Invalid("read_shown before any scene render"));
        }
        match self.read_as {
            Some(Readback::Shown | Readback::None) => {
                let raw = self.read_striped_rows(ReadbackKind::Shown)?;
                out.clear();
                out.extend_from_slice(&raw);
                self.invalidate_timing_cache();
                Ok(())
            }
            Some(Readback::Check) => {
                let colour = self.read_colour()?;
                crate::display::encode(&colour, out)
                    .map_err(|_| Error::Invalid("a sample that is not a number"))
            }
            None => Err(Error::Invalid("read_shown before any scene render")),
        }
    }

    fn set_readback(&mut self, readback: Readback) {
        self.readback = readback;
        if self.is_poisoned() {
            return;
        }
        let _ = self.send_expect_ok(
            &Request::SetReadback {
                mode: to_wire_readback(readback),
            },
            "SetReadback",
        );
    }

    fn time_parts(&mut self) {
        self.timing_enabled = true;
        self.invalidate_timing_cache();
        if self.is_poisoned() {
            return;
        }
        match self.send_and_recv(&Request::SetTiming {
            enabled: true,
            calibrate_gpu: false,
        }) {
            Ok(Response::SetTiming { timestamp_info }) => {
                if (self.caps_flags & CAP_TIMESTAMPS) != 0 {
                    self.timestamp_info = timestamp_info.map(convert_wire_ts);
                }
            }
            Ok(other) => {
                self.set_fatal(format!("unexpected response to SetTiming: {other:?}"));
            }
            Err(_) => {
                // send_and_recv already poisoned WireConn::fatal_error.
            }
        }
    }

    fn parts(&self) -> Option<[(usize, [u64; 3]); 4]> {
        self.fetch_timing_cached().and_then(|t| t.cpu_parts)
    }

    fn gpu_parts(&self) -> Option<GpuParts> {
        if (self.caps_flags & CAP_TIMESTAMPS) == 0 {
            return None;
        }
        self.fetch_timing_cached().and_then(|t| t.gpu_parts)
    }

    fn gpu_timestamp_info(&self) -> Option<GpuTimestampInfo> {
        self.timestamp_info
    }

    fn calibrate_gpu_timestamps(&mut self) -> Result<Option<GpuTimestampInfo>> {
        self.check_healthy()?;
        if (self.caps_flags & CAP_TIMESTAMPS) == 0 {
            return Ok(None);
        }
        let resp = self.send_and_recv(&Request::SetTiming {
            enabled: self.timing_enabled,
            calibrate_gpu: true,
        })?;
        match resp {
            Response::SetTiming { timestamp_info } => {
                self.timestamp_info = timestamp_info.map(convert_wire_ts);
                self.invalidate_timing_cache();
                Ok(self.timestamp_info)
            }
            other => {
                let msg = format!("unexpected response to SetTiming(calibrate): {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn make_ready(&mut self, pipelines: &[PipelineId], showing: bool) -> Result<()> {
        self.check_healthy()?;
        if pipelines.len() > MAX_PIPELINES {
            return Err(Error::Invalid("make_ready pipelines exceed cap"));
        }
        for &pid in pipelines {
            if !self.pipelines.contains_key(&pid.0) {
                return Err(Error::Invalid("make_ready unknown pipeline"));
            }
        }
        let kept = Kept::for_mode(self.readback, showing);
        let mut wire_ids = Vec::with_capacity(pipelines.len());
        for &pid in pipelines {
            wire_ids.push(self.ensure_wire_pipeline(pid.0, kept)?);
        }
        let resp = self.send_and_recv(&Request::MakeReady {
            pipelines: wire_ids,
            showing,
        })?;
        match resp {
            Response::MakeReady { pipelines_made } => {
                self.pipelines_made = pipelines_made;
                Ok(())
            }
            other => {
                let msg = format!("unexpected response to MakeReady: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn pipelines_made(&self) -> u64 {
        self.pipelines_made
    }

    fn last_scene(&self) -> Option<u64> {
        self.last_scene
    }

    fn target_budget(&self) -> Option<TargetBudget> {
        if (self.caps_flags & CAP_DYNAMIC_RENDER_SCALE) == 0 {
            return None;
        }
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if guard.fatal_error.is_some() {
            return None;
        }
        if let Err(e) = write_request(&mut guard.stream, &Request::GetTargetBudget) {
            guard.fatal_error = Some(format!("native executor write failed on GetTargetBudget: {e}"));
            return None;
        }
        match read_response(&mut guard.stream) {
            Ok(Response::TargetBudget { budget }) => Some(convert_wire_target_budget(budget)),
            // Non-critical budget query error on a cleanly framed response must not
            // tear down live frame rendering.
            Ok(Response::Error { .. }) => None,
            Ok(other) => {
                guard.fatal_error = Some(format!(
                    "unexpected response to GetTargetBudget: {other:?}"
                ));
                None
            }
            Err(e) => {
                guard.fatal_error =
                    Some(format!("native executor read failed on GetTargetBudget: {e}"));
                None
            }
        }
    }

    fn set_render_scale(&mut self, width: u32, height: u32) -> Result<()> {
        if width == 0 || width > self.width || height == 0 || height > self.height {
            return Err(Error::Invalid(
                "render scale extent must be within 1..=surface extent",
            ));
        }
        if (self.caps_flags & CAP_DYNAMIC_RENDER_SCALE) == 0 {
            return Ok(());
        }
        let resp = self.send_and_recv(&Request::SetRenderScale {
            render_width: width,
            render_height: height,
        })?;
        match resp {
            Response::Ok => Ok(()),
            other => {
                let msg = format!("unexpected response to SetRenderScale: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }

    fn set_visbuf(&mut self, enabled: bool) -> Result<bool> {
        if (self.caps_flags & CAP_VISBUF) == 0 {
            if enabled {
                return Err(Error::Device(
                    "native executor does not advertise CAP_VISBUF (rebuild/load 58-entry AOT archive)"
                        .to_string(),
                ));
            }
            return Ok(false);
        }
        let resp = self.send_and_recv(&Request::SetVisbuf { enabled })?;
        match resp {
            Response::Ok => Ok(enabled),
            other => {
                let msg = format!("unexpected response to SetVisbuf: {other:?}");
                self.set_fatal(msg.clone());
                Err(Error::Device(msg))
            }
        }
    }
}

fn convert_wire_target_budget(wire: WireTargetBudget) -> TargetBudget {
    TargetBudget {
        target_frame_us: wire.target_frame_us,
        quality_bias: match wire.quality_bias {
            WireQualityBias::Fidelity => QualityBias::Fidelity,
            WireQualityBias::Balanced => QualityBias::Balanced,
            WireQualityBias::Responsive => QualityBias::Responsive,
            WireQualityBias::Fixed => QualityBias::Fixed,
        },
        thermal_tier: match wire.thermal_tier {
            WireThermalTier::Nominal => ThermalTier::Nominal,
            WireThermalTier::Warm => ThermalTier::Warm,
            WireThermalTier::Throttling => ThermalTier::Throttling,
            WireThermalTier::Critical => ThermalTier::Critical,
        },
    }
}

fn reap_child_bounded(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

impl Drop for NativeDevice {
    fn drop(&mut self) {
        {
            let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            if guard.fatal_error.is_none() {
                let _ = guard
                    .stream
                    .set_write_timeout(Some(Duration::from_millis(500)));
                let _ = guard
                    .stream
                    .set_read_timeout(Some(Duration::from_millis(500)));
                if write_request(&mut guard.stream, &Request::Shutdown).is_ok() {
                    let _ = read_response(&mut guard.stream);
                }
            }
            // Always shut down the socket before reaping the child so an executor
            // blocked on stdin observes immediate EOF even after a fatal error.
            let _ = guard.stream.shutdown(std::net::Shutdown::Both);
        }
        if let Some(ref mut child) = self.child {
            reap_child_bounded(child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_device_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<NativeDevice>();
    }

    #[test]
    fn default_native_gpu_sock_matches_jailed_door_path() {
        assert_eq!(
            DEFAULT_NATIVE_GPU_SOCK,
            "/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock"
        );
    }

    #[test]
    fn invalid_extent_rejected_before_connecting() {
        assert!(matches!(NativeDevice::new(0, 100), Err(Error::Invalid(_))));
        assert!(matches!(NativeDevice::new(100, 0), Err(Error::Invalid(_))));
        assert!(matches!(
            NativeDevice::new(MAX_EXTENT + 1, 100),
            Err(Error::Invalid(_))
        ));
    }
}
