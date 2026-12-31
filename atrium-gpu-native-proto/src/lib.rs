//! Bounded hostile-wire protocol, pure-POD shader manifest, AOT archive
//! format, shared-memory copy-first helpers, and strict state-machine
//! validator for the Atrium native GPU executor (`atrium-gpu-native-executor`).
//!
//! Wire formats have one profile: the hostile one. Every length, count,
//! dimension, and byte offset from a peer is bounded before allocation and
//! checked with overflow-safe arithmetic. Untrusted SPIR-V is structurally
//! unrepresentable on the executor wire (`wire::Request`); it only crosses the
//! separate one-shot compiler IPC (`shader::CompileRequest`).

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod aot;
pub mod error;
#[cfg(all(unix, feature = "fdpass"))]
pub mod fdpass;
pub mod framing;
pub mod shader;
pub mod shm;
pub mod validator;
pub mod wire;

pub use aot::{AotArchive, AotCatalogEntry, AotEntry, SystemShaderId};
pub use error::{ProtoError, Result};
pub use framing::{decode_header, encode_header, read_frame, write_frame, FrameHeader, Opcode};
pub use shader::{
    compute_code_sha256, ct_eq_32, decode_compile_request, decode_compile_response,
    encode_compile_request, encode_compile_response, hmac_sha256, read_compile_request,
    read_compile_response, spirv_words_sha256, vertex_attrs_for_pipeline, vertex_format,
    vertex_layout_hash, write_compile_request, write_compile_response, CompileRequest,
    CompileResponse, CompiledShader, DescArrayDecl, DescArrayKind, ShaderAbi, ShaderManifest,
    ShaderRef, ShaderStage, ShaderTarget, VaryingInterp, VertexAttrDesc, ATTESTATION_KEY_BYTES,
    ATTESTATION_KEY_GEN_BUDGET_BYTES, ATTESTATION_KEY_GEN_BYTES, ATTESTATION_MAC_BYTES,
    COMPILE_IPC_MAGIC, COMPILE_IPC_VERSION, DEFAULT_MRT_REMAP,
};
pub use shm::{copy_from_shm, copy_from_shm_ptr};
pub use validator::{SessionValidator, ValidatorConfig};
pub use wire::{
    read_request, read_response, write_request, write_response, BlendMode, BufferUse, DrawDesc,
    GpuParts, GpuTimestampInfo, LightsDesc, PassDesc, PipelineCreateDesc, QualityBias,
    ReadbackMode, Request, Response, RowsDesc, ShareFormat, ShareTarget, TargetBudget, ThermalTier,
    CAP_CPU_BACKEND, CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHADER_SOURCE_CACHE,
    CAP_SHOW, CAP_TIMESTAMPS, CAP_VISBUF, MAX_TARGET_FRAME_US,
};

/// Wire frame magic bytes (`AGNP`: Atrium GPU Native Protocol).
pub const PROTOCOL_MAGIC: [u8; 4] = *b"AGNP";
/// Wire protocol version.
pub const PROTOCOL_VERSION: u16 = 1;
/// Non-fatal `Response::Error.code` returned when a pre-crash executor receives
/// a `ShaderRef::CompiledGen` signed under a newer broker HMAC generation
/// (`docs/spec/gpu-brokerd.md` §5.2.3).
pub const ERR_HMAC_GENERATION_STALE: u16 = 5;
/// Non-fatal `Response::Error.code` returned when a `ShaderRef::CachedSource`
/// entry was evicted or failed integrity checks between `LookupShader` and
/// `LoadCompiledPipeline`, instructing the client to compile and retry.
pub const ERR_SHADER_CACHE_MISS: u16 = 6;
/// Compiler/ABI version mixed into source-hash shader cache keys so compiler
/// upgrades (such as enabling `robust_buffer_access`) cleanly invalidate stale
/// on-disk ISA entries without reusing incompatible binaries (Finding 3).
pub const SHADER_CACHE_COMPILER_VERSION: u32 = 2;
/// Fixed little-endian frame header byte length (`magic + version + op + len`).
pub const FRAME_HEADER_BYTES: usize = 12;
/// Hard per-frame payload ceiling (16 MiB), checked before any allocation.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// AOT shader archive magic bytes (`AOTA`).
pub const AOT_MAGIC: [u8; 4] = *b"AOTA";
/// AOT shader archive format version.
pub const AOT_VERSION: u16 = 1;
/// Maximum number of entries in an AOT archive or handshake catalog.
pub const MAX_AOT_ENTRIES: usize = 256;
/// Maximum total encoded byte length of an AOT archive (32 MiB).
pub const MAX_AOT_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum ASCII name length for an AOT entry.
pub const MAX_AOT_NAME_BYTES: usize = 64;

/// Maximum render target width or height.
pub const MAX_EXTENT: u32 = 4096;
/// Maximum texture width or height.
pub const MAX_TEXTURE_DIM: u32 = 4096;
/// Maximum mip levels (`4096..=1` halving chain).
pub const MAX_MIP_LEVELS: usize = 13;
/// Maximum live textures per session.
pub const MAX_TEXTURES: usize = 1024;
/// Maximum live texture groups per session.
pub const MAX_GROUPS: usize = 1024;
/// Number of slots in a texture group.
pub const TEXTURE_GROUP_LEN: usize = 5;
/// Maximum total live texture bytes per session (1 GiB).
pub const MAX_TEXTURE_BYTES: u64 = 1u64 << 30;

/// Maximum live buffers per session.
pub const MAX_BUFFERS: usize = 4096;
/// Maximum byte size of a single buffer (256 MiB).
pub const MAX_BUFFER_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum total live buffer bytes per session (1 GiB).
pub const MAX_TOTAL_BUFFER_BYTES: u64 = 1u64 << 30;
/// Maximum live `BufferUse::Joints` buffers per session.
pub const MAX_POSES: usize = 256;
/// Maximum live `BufferUse::Own` buffers per session.
pub const MAX_OWNS: usize = 1024;
/// Exact byte size of a `BufferUse::Own` uniform buffer.
pub const OWN_BYTES: u32 = 64;
/// Byte size of one skinning joint record.
pub const JOINT_BYTES: u32 = 48;
/// Maximum joints in one `BufferUse::Joints` buffer.
pub const MAX_JOINTS: u32 = 256;
/// Maximum byte size of one `BufferUse::Joints` buffer (`MAX_JOINTS * JOINT_BYTES`).
pub const JOINTS_BLOCK: u64 = (MAX_JOINTS as u64) * (JOINT_BYTES as u64);
/// Byte size of one instanced row record.
pub const ROW_BYTES: u32 = 52;

/// Maximum live shadow targets per session.
pub const MAX_SHADOW_TARGETS: usize = 32;
/// Maximum shadow target side length in pixels.
pub const MAX_SHADOW_SIDE: u32 = 8192;

/// Maximum live pipelines per session.
pub const MAX_PIPELINES: usize = 256;
/// Minimum vertex stride in bytes (XYZ `f32`).
pub const MIN_VERTEX_STRIDE: u32 = 12;
/// Maximum vertex stride in bytes.
pub const MAX_VERTEX_STRIDE: u32 = 2048;
/// Maximum draw push-constant byte length.
pub const MAX_DRAW_CONSTANTS: usize = 128;
/// Maximum frame push-constant byte length.
pub const MAX_FRAME_CONSTANTS: usize = 512;
/// Maximum spot shadow maps referenced in a light table.
pub const MAX_SPOT_SHADOWS: usize = 4;
/// Maximum light table byte length (`12288 + 4 * 64 + 32`).
pub const MAX_LIGHT_TABLE: usize = 12_576;
/// Maximum draws per render pass (`draws.len() + depth_prepass.len()`).
pub const MAX_DRAWS: usize = 16_384;

/// Maximum compiled shader ISA binary byte length (1 MiB).
pub const MAX_BINARY_BYTES: usize = 1024 * 1024;
/// Maximum compiled shader ISA binary dword count (`MAX_BINARY_BYTES / 4`).
pub const MAX_BINARY_DWORDS: usize = MAX_BINARY_BYTES / 4;
/// Maximum SPIR-V byte length accepted by the isolated compiler IPC (1 MiB).
pub const MAX_SPIRV_BYTES: usize = 1024 * 1024;
/// Maximum SPIR-V word count accepted by the isolated compiler IPC.
pub const MAX_SPIRV_WORDS: usize = MAX_SPIRV_BYTES / 4;

/// Maximum VGPRs per lane.
pub const MAX_VGPRS: u32 = 256;
/// Maximum SGPRs per wave.
pub const MAX_SGPRS: u32 = 106;
/// Maximum workgroup LDS bytes.
pub const MAX_LDS_BYTES: u32 = 65_536;
/// Maximum per-lane scratch spill dwords.
pub const MAX_SCRATCH_DWORDS: u32 = 65_536;
/// Hardware user-SGPR ceiling on GFX10.3 and GFX12.
pub const MAX_USER_SGPRS: usize = 16;
/// Maximum inline push-constant dwords.
pub const MAX_INLINE_PUSH_DWORDS: u8 = 8;
/// Maximum shader resource bindings per class in `ShaderAbi`.
pub const MAX_SHADER_BINDINGS: usize = 64;
/// Maximum vertex attributes per vertex shader.
pub const MAX_VERTEX_ATTRS: usize = 16;
/// Maximum vertex buffer binding slots.
pub const MAX_VERTEX_BINDINGS: u32 = 4;
/// Maximum inter-stage varying slots (`vs_params` / `ps_inputs`).
pub const MAX_VARYINGS: usize = 16;
/// Maximum shader export entries in `ShaderManifest`.
pub const MAX_SHADER_EXPORTS: usize = 16;
/// Maximum descriptor-table byte size.
pub const MAX_DESC_TABLE_BYTES: u32 = 65_536;
/// Maximum compute workgroup thread product (`local_size[0] * [1] * [2]`).
pub const MAX_WORKGROUP_THREADS: u32 = 1024;
/// Maximum UTF-8 string length for adapter names and error messages.
pub const MAX_STRING_BYTES: usize = 256;
/// Maximum encoded `CompileRequest` payload bytes (2 MiB).
pub const MAX_COMPILE_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Maximum encoded `CompileResponse` payload bytes (2 MiB).
pub const MAX_COMPILE_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
