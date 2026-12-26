//! Typed payloads for each `OP_GPU_*` envelope op.
//!
//! All payloads serialise via postcard, matching `fresco-protocol`'s
//! convention. Wire encoding is deterministic; field order in these
//! structs is the field order on the wire.
//!
//! Phase 1 covers the ops needed for vestibulum to render end-to-end:
//! handshake, memory regions, images/buffers, samplers, shaders,
//! pipelines, fences, frame submit, fence wait. Bundle ops and
//! surface-share are wire-defined but their full schemas land in
//! Phase 2 alongside the Vulkan ICD work.
//!
//! See `docs/spec/aqueduct-gpu.md` §4 for the wire format and §5
//! for the in-frame command stream encoded inside `SubmitFramePayload`.

use serde::{Deserialize, Serialize};

use crate::backends::BackendId;
use crate::ids::ResourceId;

// ───── Handshake ──────────────────────────────────────────────────

/// Client → server: initial handshake. The first envelope on every
/// connection. Carries the protocol version the client wants and the
/// kind of consumer (frescod renderer vs Vulkan ICD vs other) so the
/// host can apply appropriate defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakePayload {
    /// Client-supported protocol version. Currently the only value
    /// is 1; the wire spec lives in `aqueduct-gpu.md` and bumps in
    /// lockstep with any breaking change.
    pub protocol_version: u32,
    /// Type of consumer attaching. The host may apply different
    /// resource quotas / sandbox defaults depending on the kind.
    pub client_kind: ClientKind,
}

/// What kind of aqueduct-gpu client is connecting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ClientKind {
    /// frescod's compositor renderer.
    FrescodRenderer = 1,
    /// atrium-vk-icd serving a Vulkan app.
    VulkanIcd       = 2,
    /// Bundle dispatcher (third-party scene-graph extension).
    BundleDispatch  = 3,
    /// Debug/diagnostic tool — no guarantees about resource quotas.
    DebugTool       = 4,
}

/// Server → client: handshake response. Communicates which backend
/// is in use, what protocol version the host speaks, and the
/// format-rules table (whose layout is opaque at this layer — clients
/// either know it from their build or query specific entries via
/// follow-up ops).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeResponse {
    /// Negotiated protocol version (== min(client, server)).
    pub protocol_version: u32,
    /// The backend the host endpoint will execute commands on.
    pub backend: BackendId,
    /// Capability flags advertised by the host. Bit set = supported.
    /// Bit assignments live in this struct's `caps_*` constants.
    pub caps: u64,
    /// Maximum frame command stream size in bytes. Clients clamp
    /// their FrameBuilder against this.
    pub max_frame_bytes: u32,
    /// Maximum number of concurrent in-flight fences.
    pub max_fences_inflight: u32,
    /// Optional explicit target profile (subgroup size, depth formats, VA bits, arch labels).
    #[serde(default)]
    pub profile: Option<crate::backends::BackendProfile>,
}

impl HandshakeResponse {
    /// Host supports `OP_GPU_BUNDLE_LOAD` (third-party bundles).
    pub const CAPS_BUNDLE_LOAD:     u64 = 1 << 0;
    /// Host supports `OP_GPU_SHARE_SURFACE` (compositor present).
    pub const CAPS_SHARE_SURFACE:   u64 = 1 << 1;
    /// Host supports compute shaders.
    pub const CAPS_COMPUTE:         u64 = 1 << 2;
    /// Host supports SPIR-V upload (the cold path). Hosts that
    /// require AOT-only can clear this bit.
    pub const CAPS_SPIRV_UPLOAD:    u64 = 1 << 3;
    /// Host supports surface-share with the compositor.
    /// (Bring-up: yes; thin-client/headless host: no.)
    pub const CAPS_COMPOSITION:     u64 = 1 << 4;

    /// Compute-only executor acknowledges resource creation, writes and submits.
    /// A successful submit response means its device fence has completed.
    pub const CAPS_CHECKED_COMPUTE: u64 = 1 << 5;
    /// Checked RGBA8 offscreen triangle and full image readback.
    pub const CAPS_CHECKED_GRAPHICS: u64 = 1 << 6;
    /// Checked graphics additionally supports smooth RGBA from interleaved vertices.
    pub const CAPS_VERTEX_COLOR: u64 = 1 << 7;

    // ─── Tier-1 software backend capabilities ─────────────────────
    //
    // Bits set by SoftwareBackend (`aqueduct-gpu-host`) to advertise
    // which Atrium-native bundle ops it can rasterise on CPU via
    // tiny-skia. See `docs/spec/aqueduct-gpu.md` §6.5. Clients use
    // these to gate fallback-vs-refuse decisions when running on a
    // SW host. Tier-2 (general SW Vulkan) is a separate capability
    // that no current backend advertises.

    /// SoftwareBackend can rasterise atrium-core's rect op.
    pub const CAPS_TIER1_RECT:      u64 = 1 << 8;
    /// SoftwareBackend can rasterise atrium-text's glyph_run op.
    pub const CAPS_TIER1_TEXT:      u64 = 1 << 9;
    /// SoftwareBackend can rasterise atrium-core's textured-rect op.
    pub const CAPS_TIER1_TEXTURE:   u64 = 1 << 10;
    /// SoftwareBackend can rasterise atrium-core's path op.
    pub const CAPS_TIER1_PATH:      u64 = 1 << 11;

    // ─── Vulkan 1.3 & Hardware Ray Tracing capabilities ──────────

    /// Host supports full Vulkan 1.3 graphics (`VK_KHR_dynamic_rendering`,
    /// `VK_KHR_synchronization2`, `VK_KHR_push_descriptor`, copy/indirect ops).
    pub const CAPS_FULL_GRAPHICS:         u64 = 1 << 12;
    /// Host supports `VK_KHR_buffer_device_address`.
    pub const CAPS_BUFFER_DEVICE_ADDRESS: u64 = 1 << 13;
    /// Host supports `VK_KHR_ray_query` and acceleration structures.
    pub const CAPS_RAY_QUERY:             u64 = 1 << 14;
    /// Host supports `VK_KHR_ray_tracing_pipeline`.
    pub const CAPS_RAY_TRACING_PIPELINE:  u64 = 1 << 15;
    /// Host supports descriptor indexing (`VK_EXT_descriptor_indexing` / `BindDescriptorArray`).
    pub const CAPS_DESCRIPTOR_INDEXING:   u64 = 1 << 16;
    /// Host supports GPU occlusion & timestamp query pools (`OP_GPU_QUERY_POOL_*`).
    pub const CAPS_GPU_QUERIES:           u64 = 1 << 17;
    /// Host supports indirect draw count commands (`DrawIndirectCount` / `DrawIndexedIndirectCount`).
    pub const CAPS_DRAW_INDIRECT_COUNT:   u64 = 1 << 18;
    /// Host supports 4x MSAA images and `FrameOp::ResolveImage` (`VK_SAMPLE_COUNT_4_BIT`).
    pub const CAPS_MSAA_4X:               u64 = 1 << 19;
    /// Host supports timeline semaphores (`VK_KHR_timeline_semaphore`).
    pub const CAPS_TIMELINE_SEMAPHORE:    u64 = 1 << 20;
    /// Host supports 64-bit integer and 16-bit float shader operations (`shaderInt64`, `shaderFloat16`).
    pub const CAPS_SHADER_I64_F16:        u64 = 1 << 21;
    /// Host supports 8-bit/16-bit shader integers, 8/16-bit storage access,
    /// and `SPV_KHR_integer_dot_product`.
    pub const CAPS_SHADER_I8_I16_DOT:     u64 = 1 << 22;
    /// Host supports extended Wave 8A frame commands (`DispatchBase`, `ClearColorImage`,
    /// `ClearDepthStencilImage`, `UpdateBuffer`, `SetBlendConstants`, and pipeline `LogicOp`).
    pub const CAPS_EXTENDED_CMDS:         u64 = 1 << 23;
    /// Host supports BC1-BC7 block-compressed image formats (`WireImageFormat::is_bc()`).
    pub const CAPS_BC_FORMATS:            u64 = 1 << 24;
    /// Host supports multiview render passes (`FrameOp::SetViewIndex`) and GPU events
    /// (`FrameOp::SetEvent`, `FrameOp::ResetEvent`, `FrameOp::WaitEvents`).
    pub const CAPS_MULTIVIEW_SUBPASS:     u64 = 1 << 25;
    /// Host renders to, clears, copies and samples the 32-bit-per-channel
    /// colour formats `R32_SFLOAT`, `R32_UINT`, `R32G32_UINT` and
    /// `R32G32B32A32_SFLOAT` at full precision, and samples `D32_SFLOAT`
    /// depth images, without the rest of [`Self::CAPS_FULL_GRAPHICS`].
    /// The CPU (Tier-2) backend sets it so renderers that keep HDR colour
    /// and per-pixel ids in such targets run off-card.
    pub const CAPS_WIDE_COLOR_TARGETS:    u64 = 1 << 26;

    /// Resolve the effective [`BackendProfile`] from [`Self::profile`] (sanitized)
    /// or synthesize the default profile for [`Self::backend`] and [`Self::caps`].
    pub fn resolved_profile(&self) -> crate::backends::BackendProfile {
        match &self.profile {
            Some(p) => p.sanitized(),
            None => crate::backends::BackendProfile::for_backend(
                self.backend,
                (self.caps & Self::CAPS_FULL_GRAPHICS) != 0,
            ),
        }
    }
}

// ───── Memory regions ─────────────────────────────────────────────

/// Client → server: allocate a shared-memory region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCreatePayload {
    /// Client-assigned ID for this region.
    pub region_id: ResourceId,
    /// Size in bytes; will be rounded up to host page size.
    pub size:      u64,
    /// Intended use; influences allocator choice host-side.
    pub usage:     MemoryUsage,
}

/// Server → client: response to memory create — carries the import
/// token the kmod uses to expose the region to userspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCreateResponse {
    /// Echoes the client's pre-assigned region_id.
    pub region_id: ResourceId,
    /// Page-aligned actual size (may be larger than requested).
    pub size: u64,
    /// Hint for VA mapping stability. The kmod is free to ignore it.
    pub host_va_hint: u64,
    /// Opaque token the guest kmod resolves via `IOC_GPU_IMPORT_REGION`.
    pub atrium_gpu_token: [u8; 32],
}

/// Client → server: a map fd for a host-visible region (`OP_GPU_MEMORY_MAP_FD`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryMapFdPayload {
    /// The region, created earlier on this connection.
    pub region_id: ResourceId,
}

/// Server → client: the map fd travels with this message. It maps read and
/// write (never exec), refuses every ioctl, and covers `size` bytes, at least
/// the region's size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryMapFdResponse {
    /// Echoes the request.
    pub region_id: ResourceId,
    /// Bytes the fd maps (page-aligned).
    pub size: u64,
}

/// What category of memory this region is for. Influences whether
/// the host endpoint allocates from a GPU-visible heap, a CPU-coherent
/// heap, etc.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum MemoryUsage {
    /// Vertex/index/uniform/storage buffer backing.
    BufferBacking = 1,
    /// Image (texture / render target) backing.
    ImageBacking  = 2,
    /// Staging / upload buffer (CPU-mutable, GPU-readable).
    Staging       = 3,
    /// Scanout target — restricted via Portcullis `gpu.scanout` cap.
    /// See `docs/spec/aqueduct-gpu.md` §12.4.
    Scanout       = 4,
}

/// Destroy a region. After this envelope is processed, the region_id
/// is invalid; mapping it via the kmod fails with `ENOENT`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDestroyPayload {
    /// The region to release.
    pub region_id: ResourceId,
}

// ───── Images ─────────────────────────────────────────────────────

fn default_image_samples() -> u32 {
    1
}

/// Wire image format encoded using Vulkan `VkFormat` numeric discriminants.
///
/// Covers the base colour/depth formats, mandatory Vulkan 1.3 uncompressed
/// formats, and BC1-BC7 block-compressed formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum WireImageFormat {
    /// `VK_FORMAT_R5G6B5_UNORM_PACK16` (2 bytes/pixel).
    R5G6B5Unorm     = 4,
    /// `VK_FORMAT_R8_UNORM` (1 byte/pixel).
    R8Unorm         = 9,
    /// `VK_FORMAT_R8_SNORM` (1 byte/pixel).
    R8Snorm         = 10,
    /// `VK_FORMAT_R8_UINT` (1 byte/pixel).
    R8Uint          = 13,
    /// `VK_FORMAT_R8_SINT` (1 byte/pixel).
    R8Sint          = 14,
    /// `VK_FORMAT_R8G8_UNORM` (2 bytes/pixel).
    Rg8Unorm        = 16,
    /// `VK_FORMAT_R8G8_SNORM` (2 bytes/pixel).
    Rg8Snorm        = 17,
    /// `VK_FORMAT_R8G8_UINT` (2 bytes/pixel).
    Rg8Uint         = 20,
    /// `VK_FORMAT_R8G8_SINT` (2 bytes/pixel).
    Rg8Sint         = 21,
    /// `VK_FORMAT_R8G8B8A8_UNORM` (4 bytes/pixel).
    Rgba8Unorm      = 37,
    /// `VK_FORMAT_R8G8B8A8_SNORM` (4 bytes/pixel).
    Rgba8Snorm      = 38,
    /// `VK_FORMAT_R8G8B8A8_UINT` (4 bytes/pixel).
    Rgba8Uint       = 41,
    /// `VK_FORMAT_R8G8B8A8_SINT` (4 bytes/pixel).
    Rgba8Sint       = 42,
    /// `VK_FORMAT_R8G8B8A8_SRGB` (4 bytes/pixel).
    Rgba8Srgb       = 43,
    /// `VK_FORMAT_B8G8R8A8_UNORM` (4 bytes/pixel).
    Bgra8Unorm      = 44,
    /// `VK_FORMAT_B8G8R8A8_SRGB` (4 bytes/pixel).
    Bgra8Srgb       = 50,
    /// `VK_FORMAT_A2B10G10R10_UNORM_PACK32` (4 bytes/pixel).
    A2b10g10r10Unorm = 64,
    /// `VK_FORMAT_R16_UNORM` (2 bytes/pixel).
    R16Unorm        = 70,
    /// `VK_FORMAT_R16_SNORM` (2 bytes/pixel).
    R16Snorm        = 71,
    /// `VK_FORMAT_R16_UINT` (2 bytes/pixel).
    R16Uint         = 74,
    /// `VK_FORMAT_R16_SINT` (2 bytes/pixel).
    R16Sint         = 75,
    /// `VK_FORMAT_R16_SFLOAT` (2 bytes/pixel).
    R16Sfloat       = 76,
    /// `VK_FORMAT_R16G16_UNORM` (4 bytes/pixel).
    Rg16Unorm       = 77,
    /// `VK_FORMAT_R16G16_SNORM` (4 bytes/pixel).
    Rg16Snorm       = 78,
    /// `VK_FORMAT_R16G16_UINT` (4 bytes/pixel).
    Rg16Uint        = 81,
    /// `VK_FORMAT_R16G16_SINT` (4 bytes/pixel).
    Rg16Sint        = 82,
    /// `VK_FORMAT_R16G16_SFLOAT` (4 bytes/pixel).
    Rg16Sfloat      = 83,
    /// `VK_FORMAT_R16G16B16A16_UNORM` (8 bytes/pixel).
    Rgba16Unorm     = 91,
    /// `VK_FORMAT_R16G16B16A16_SNORM` (8 bytes/pixel).
    Rgba16Snorm     = 92,
    /// `VK_FORMAT_R16G16B16A16_UINT` (8 bytes/pixel).
    Rgba16Uint      = 95,
    /// `VK_FORMAT_R16G16B16A16_SINT` (8 bytes/pixel).
    Rgba16Sint      = 96,
    /// `VK_FORMAT_R16G16B16A16_SFLOAT` (8 bytes/pixel).
    Rgba16Sfloat    = 97,
    /// `VK_FORMAT_R32_UINT` (4 bytes/pixel).
    R32Uint         = 98,
    /// `VK_FORMAT_R32_SINT` (4 bytes/pixel).
    R32Sint         = 99,
    /// `VK_FORMAT_R32_SFLOAT` (4 bytes/pixel).
    R32Sfloat       = 100,
    /// `VK_FORMAT_R32G32_UINT` (8 bytes/pixel).
    Rg32Uint        = 101,
    /// `VK_FORMAT_R32G32_SINT` (8 bytes/pixel).
    Rg32Sint        = 102,
    /// `VK_FORMAT_R32G32_SFLOAT` (8 bytes/pixel).
    Rg32Sfloat      = 103,
    /// `VK_FORMAT_R32G32B32A32_UINT` (16 bytes/pixel).
    Rgba32Uint      = 107,
    /// `VK_FORMAT_R32G32B32A32_SINT` (16 bytes/pixel).
    Rgba32Sint      = 108,
    /// `VK_FORMAT_R32G32B32A32_SFLOAT` (16 bytes/pixel).
    Rgba32Sfloat    = 109,
    /// `VK_FORMAT_B10G11R11_UFLOAT_PACK32` (4 bytes/pixel).
    B10G11R11Ufloat = 122,
    /// `VK_FORMAT_D16_UNORM` (2 bytes/pixel).
    D16Unorm        = 124,
    /// `VK_FORMAT_D32_SFLOAT` (4 bytes/pixel).
    D32Sfloat       = 126,
    /// `VK_FORMAT_D24_UNORM_S8_UINT` (4 bytes/pixel).
    D24UnormS8Uint  = 129,
    /// `VK_FORMAT_D32_SFLOAT_S8_UINT` (8 bytes/pixel).
    D32SfloatS8Uint = 130,
    /// `VK_FORMAT_BC1_RGB_UNORM_BLOCK` (4x4 block, 8 bytes/block).
    Bc1RgbUnorm     = 131,
    /// `VK_FORMAT_BC1_RGB_SRGB_BLOCK` (4x4 block, 8 bytes/block).
    Bc1RgbSrgb      = 132,
    /// `VK_FORMAT_BC1_RGBA_UNORM_BLOCK` (4x4 block, 8 bytes/block).
    Bc1RgbaUnorm    = 133,
    /// `VK_FORMAT_BC1_RGBA_SRGB_BLOCK` (4x4 block, 8 bytes/block).
    Bc1RgbaSrgb     = 134,
    /// `VK_FORMAT_BC2_UNORM_BLOCK` (4x4 block, 16 bytes/block).
    Bc2Unorm        = 135,
    /// `VK_FORMAT_BC2_SRGB_BLOCK` (4x4 block, 16 bytes/block).
    Bc2Srgb         = 136,
    /// `VK_FORMAT_BC3_UNORM_BLOCK` (4x4 block, 16 bytes/block).
    Bc3Unorm        = 137,
    /// `VK_FORMAT_BC3_SRGB_BLOCK` (4x4 block, 16 bytes/block).
    Bc3Srgb         = 138,
    /// `VK_FORMAT_BC4_UNORM_BLOCK` (4x4 block, 8 bytes/block).
    Bc4Unorm        = 139,
    /// `VK_FORMAT_BC4_SNORM_BLOCK` (4x4 block, 8 bytes/block).
    Bc4Snorm        = 140,
    /// `VK_FORMAT_BC5_UNORM_BLOCK` (4x4 block, 16 bytes/block).
    Bc5Unorm        = 141,
    /// `VK_FORMAT_BC5_SNORM_BLOCK` (4x4 block, 16 bytes/block).
    Bc5Snorm        = 142,
    /// `VK_FORMAT_BC6H_UFLOAT_BLOCK` (4x4 block, 16 bytes/block).
    Bc6hUfloat      = 143,
    /// `VK_FORMAT_BC6H_SFLOAT_BLOCK` (4x4 block, 16 bytes/block).
    Bc6hSfloat      = 144,
    /// `VK_FORMAT_BC7_UNORM_BLOCK` (4x4 block, 16 bytes/block).
    Bc7Unorm        = 145,
    /// `VK_FORMAT_BC7_SRGB_BLOCK` (4x4 block, 16 bytes/block).
    Bc7Srgb         = 146,
}

impl WireImageFormat {
    /// All known `WireImageFormat` variants in ascending `VkFormat` order.
    pub const ALL: &'static [Self] = &[
        Self::R5G6B5Unorm,
        Self::R8Unorm,
        Self::R8Snorm,
        Self::R8Uint,
        Self::R8Sint,
        Self::Rg8Unorm,
        Self::Rg8Snorm,
        Self::Rg8Uint,
        Self::Rg8Sint,
        Self::Rgba8Unorm,
        Self::Rgba8Snorm,
        Self::Rgba8Uint,
        Self::Rgba8Sint,
        Self::Rgba8Srgb,
        Self::Bgra8Unorm,
        Self::Bgra8Srgb,
        Self::A2b10g10r10Unorm,
        Self::R16Unorm,
        Self::R16Snorm,
        Self::R16Uint,
        Self::R16Sint,
        Self::R16Sfloat,
        Self::Rg16Unorm,
        Self::Rg16Snorm,
        Self::Rg16Uint,
        Self::Rg16Sint,
        Self::Rg16Sfloat,
        Self::Rgba16Unorm,
        Self::Rgba16Snorm,
        Self::Rgba16Uint,
        Self::Rgba16Sint,
        Self::Rgba16Sfloat,
        Self::R32Uint,
        Self::R32Sint,
        Self::R32Sfloat,
        Self::Rg32Uint,
        Self::Rg32Sint,
        Self::Rg32Sfloat,
        Self::Rgba32Uint,
        Self::Rgba32Sint,
        Self::Rgba32Sfloat,
        Self::B10G11R11Ufloat,
        Self::D16Unorm,
        Self::D32Sfloat,
        Self::D24UnormS8Uint,
        Self::D32SfloatS8Uint,
        Self::Bc1RgbUnorm,
        Self::Bc1RgbSrgb,
        Self::Bc1RgbaUnorm,
        Self::Bc1RgbaSrgb,
        Self::Bc2Unorm,
        Self::Bc2Srgb,
        Self::Bc3Unorm,
        Self::Bc3Srgb,
        Self::Bc4Unorm,
        Self::Bc4Snorm,
        Self::Bc5Unorm,
        Self::Bc5Snorm,
        Self::Bc6hUfloat,
        Self::Bc6hSfloat,
        Self::Bc7Unorm,
        Self::Bc7Srgb,
    ];

    /// Return the slice of all known `WireImageFormat` variants.
    pub const fn all() -> &'static [Self] {
        Self::ALL
    }

    /// Decode a Vulkan `VkFormat` numeric value into `WireImageFormat`.
    pub const fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            4 => Self::R5G6B5Unorm,
            9 => Self::R8Unorm,
            10 => Self::R8Snorm,
            13 => Self::R8Uint,
            14 => Self::R8Sint,
            16 => Self::Rg8Unorm,
            17 => Self::Rg8Snorm,
            20 => Self::Rg8Uint,
            21 => Self::Rg8Sint,
            37 => Self::Rgba8Unorm,
            38 => Self::Rgba8Snorm,
            41 => Self::Rgba8Uint,
            42 => Self::Rgba8Sint,
            43 => Self::Rgba8Srgb,
            44 => Self::Bgra8Unorm,
            50 => Self::Bgra8Srgb,
            64 => Self::A2b10g10r10Unorm,
            70 => Self::R16Unorm,
            71 => Self::R16Snorm,
            74 => Self::R16Uint,
            75 => Self::R16Sint,
            76 => Self::R16Sfloat,
            77 => Self::Rg16Unorm,
            78 => Self::Rg16Snorm,
            81 => Self::Rg16Uint,
            82 => Self::Rg16Sint,
            83 => Self::Rg16Sfloat,
            91 => Self::Rgba16Unorm,
            92 => Self::Rgba16Snorm,
            95 => Self::Rgba16Uint,
            96 => Self::Rgba16Sint,
            97 => Self::Rgba16Sfloat,
            98 => Self::R32Uint,
            99 => Self::R32Sint,
            100 => Self::R32Sfloat,
            101 => Self::Rg32Uint,
            102 => Self::Rg32Sint,
            103 => Self::Rg32Sfloat,
            107 => Self::Rgba32Uint,
            108 => Self::Rgba32Sint,
            109 => Self::Rgba32Sfloat,
            122 => Self::B10G11R11Ufloat,
            124 => Self::D16Unorm,
            126 => Self::D32Sfloat,
            129 => Self::D24UnormS8Uint,
            130 => Self::D32SfloatS8Uint,
            131 => Self::Bc1RgbUnorm,
            132 => Self::Bc1RgbSrgb,
            133 => Self::Bc1RgbaUnorm,
            134 => Self::Bc1RgbaSrgb,
            135 => Self::Bc2Unorm,
            136 => Self::Bc2Srgb,
            137 => Self::Bc3Unorm,
            138 => Self::Bc3Srgb,
            139 => Self::Bc4Unorm,
            140 => Self::Bc4Snorm,
            141 => Self::Bc5Unorm,
            142 => Self::Bc5Snorm,
            143 => Self::Bc6hUfloat,
            144 => Self::Bc6hSfloat,
            145 => Self::Bc7Unorm,
            146 => Self::Bc7Srgb,
            _ => return None,
        })
    }

    /// Return the Vulkan `VkFormat` numeric discriminant.
    pub const fn to_u32(self) -> u32 {
        self as u32
    }

    /// Whether this format is a BC1-BC7 4x4 block-compressed format.
    pub const fn is_bc(self) -> bool {
        matches!(
            self,
            Self::Bc1RgbUnorm
                | Self::Bc1RgbSrgb
                | Self::Bc1RgbaUnorm
                | Self::Bc1RgbaSrgb
                | Self::Bc2Unorm
                | Self::Bc2Srgb
                | Self::Bc3Unorm
                | Self::Bc3Srgb
                | Self::Bc4Unorm
                | Self::Bc4Snorm
                | Self::Bc5Unorm
                | Self::Bc5Snorm
                | Self::Bc6hUfloat
                | Self::Bc6hSfloat
                | Self::Bc7Unorm
                | Self::Bc7Srgb
        )
    }

    /// Texel block dimensions `(width, height)`: `(4, 4)` for BC1-BC7, `(1, 1)` otherwise.
    pub const fn block_extent(self) -> (u32, u32) {
        if self.is_bc() {
            (4, 4)
        } else {
            (1, 1)
        }
    }

    /// Bytes per compressed block (`8` for BC1/BC4, `16` for BC2/BC3/BC5/BC6H/BC7),
    /// or `bytes_per_pixel()` for uncompressed formats.
    pub const fn block_bytes(self) -> u32 {
        match self {
            Self::Bc1RgbUnorm
            | Self::Bc1RgbSrgb
            | Self::Bc1RgbaUnorm
            | Self::Bc1RgbaSrgb
            | Self::Bc4Unorm
            | Self::Bc4Snorm => 8,
            Self::Bc2Unorm
            | Self::Bc2Srgb
            | Self::Bc3Unorm
            | Self::Bc3Srgb
            | Self::Bc5Unorm
            | Self::Bc5Snorm
            | Self::Bc6hUfloat
            | Self::Bc6hSfloat
            | Self::Bc7Unorm
            | Self::Bc7Srgb => 16,
            _ => self.bytes_per_pixel(),
        }
    }

    /// Bytes per pixel for uncompressed formats.
    ///
    /// For BC1-BC7 block-compressed formats this returns `1` as a safe non-zero
    /// sentinel; callers checking [`Self::is_bc`] must use [`Self::block_bytes`]
    /// and [`Self::block_extent`] instead.
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::R8Unorm | Self::R8Snorm | Self::R8Uint | Self::R8Sint => 1,
            Self::R5G6B5Unorm
            | Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rg8Uint
            | Self::Rg8Sint
            | Self::R16Unorm
            | Self::R16Snorm
            | Self::R16Uint
            | Self::R16Sint
            | Self::R16Sfloat
            | Self::D16Unorm => 2,
            Self::Rgba8Unorm
            | Self::Rgba8Snorm
            | Self::Rgba8Uint
            | Self::Rgba8Sint
            | Self::Rgba8Srgb
            | Self::Bgra8Unorm
            | Self::Bgra8Srgb
            | Self::A2b10g10r10Unorm
            | Self::Rg16Unorm
            | Self::Rg16Snorm
            | Self::Rg16Uint
            | Self::Rg16Sint
            | Self::Rg16Sfloat
            | Self::R32Uint
            | Self::R32Sint
            | Self::R32Sfloat
            | Self::B10G11R11Ufloat
            | Self::D32Sfloat
            | Self::D24UnormS8Uint => 4,
            Self::Rgba16Unorm
            | Self::Rgba16Snorm
            | Self::Rgba16Uint
            | Self::Rgba16Sint
            | Self::Rgba16Sfloat
            | Self::Rg32Uint
            | Self::Rg32Sint
            | Self::Rg32Sfloat
            | Self::D32SfloatS8Uint => 8,
            Self::Rgba32Uint | Self::Rgba32Sint | Self::Rgba32Sfloat => 16,
            Self::Bc1RgbUnorm
            | Self::Bc1RgbSrgb
            | Self::Bc1RgbaUnorm
            | Self::Bc1RgbaSrgb
            | Self::Bc2Unorm
            | Self::Bc2Srgb
            | Self::Bc3Unorm
            | Self::Bc3Srgb
            | Self::Bc4Unorm
            | Self::Bc4Snorm
            | Self::Bc5Unorm
            | Self::Bc5Snorm
            | Self::Bc6hUfloat
            | Self::Bc6hSfloat
            | Self::Bc7Unorm
            | Self::Bc7Srgb => 1,
        }
    }
}

impl TryFrom<u32> for WireImageFormat {
    type Error = u32;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::from_u32(value).ok_or(value)
    }
}

impl From<WireImageFormat> for u32 {
    fn from(fmt: WireImageFormat) -> Self {
        fmt.to_u32()
    }
}

/// Client → server: create an image. ID pre-assigned; no response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageCreatePayload {
    /// Client-assigned ID.
    pub image_id: ResourceId,
    /// Memory region backing this image. Region must be `ImageBacking`
    /// or `Scanout`; offset within the region is `region_offset`.
    pub backing_region: ResourceId,
    /// Byte offset within the backing region.
    pub region_offset: u64,
    /// Pixel format. Encoded as the Vulkan VkFormat value for
    /// portability; the host endpoint maps to its backend's
    /// equivalent (MTLPixelFormat etc.).
    pub format: u32,
    /// Image extent.
    pub width: u32,
    /// Image extent.
    pub height: u32,
    /// Image extent (1 for 2D, >1 for 3D).
    pub depth: u32,
    /// Mipmap level count (1 = no mips).
    pub mip_levels: u32,
    /// Array layer count (1 = non-array, 6 = cubemap).
    pub array_layers: u32,
    /// Image usage flags. Encoded as VkImageUsageFlags bitset for
    /// portability.
    pub usage: u32,
    /// Sample count (`1` for single-sampled or `4` for 4x MSAA; default `1`).
    #[serde(default = "default_image_samples")]
    pub samples: u32,
}

impl ImageCreatePayload {
    /// Internal `usage` bit set by Vulkan ICD when `imageType == VK_IMAGE_TYPE_3D`
    /// so `depth == 1` 3D images use GFX12's implicit 128B linear row pitch rather than
    /// 2D tiled / 256B-aligned layouts.
    pub const USAGE_TYPE_3D_BIT: u32 = 1 << 31;

    /// Internal `usage` bit set by the Vulkan ICD for an optimal-tiling image
    /// that is never presented or shared with another process and whose
    /// memory requirement covers 64 KiB tiling. A backend may tile such an
    /// image; an image without it keeps a linear layout where the backend
    /// gives it one.
    pub const USAGE_DEVICE_PRIVATE_BIT: u32 = 1 << 30;

    /// Returns true if this image is a 3D volume (`depth > 1` or [`Self::USAGE_TYPE_3D_BIT`]).
    #[must_use]
    pub const fn is_3d(&self) -> bool {
        self.depth > 1 || (self.usage & Self::USAGE_TYPE_3D_BIT) != 0
    }

    /// Validate image format, dimensions, mip/layer bounds, sample count,
    /// block-compressed constraints, and checked byte-size overflow.
    pub fn validate(&self) -> Result<(), String> {
        let fmt = WireImageFormat::from_u32(self.format)
            .ok_or_else(|| format!("unknown image format {}", self.format))?;

        if self.width == 0 || self.height == 0 || self.depth == 0 {
            return Err("image extent dimensions must be >= 1".into());
        }
        if self.mip_levels == 0 || self.array_layers == 0 {
            return Err("image mip_levels and array_layers must be >= 1".into());
        }

        let max_dim = self.width.max(self.height).max(self.depth);
        let max_mips = 32 - max_dim.leading_zeros();
        if self.mip_levels > max_mips {
            return Err(format!(
                "image mip_levels {} exceeds maximum {} for {}x{}x{}",
                self.mip_levels, max_mips, self.width, self.height, self.depth
            ));
        }

        match self.samples {
            1 => {}
            4 => {
                if fmt.is_bc() {
                    return Err("block-compressed formats do not support multisampling".into());
                }
                if self.depth != 1 {
                    return Err("4x MSAA images require depth == 1".into());
                }
            }
            other => {
                return Err(format!(
                    "unsupported image sample count {other} (expected 1 or 4)"
                ));
            }
        }

        if fmt.is_bc() && self.depth != 1 {
            return Err("block-compressed formats require depth == 1".into());
        }
        if fmt.is_bc() && (self.usage & (0x08 | 0x10 | 0x20) != 0) {
            return Err(
                "block-compressed formats cannot use STORAGE, COLOR_ATTACHMENT, or DEPTH_STENCIL_ATTACHMENT"
                    .into(),
            );
        }

        let (bw, bh) = fmt.block_extent();
        let block_bytes = u64::from(fmt.block_bytes());
        let mut one_layer_bytes = 0u64;
        for level in 0..self.mip_levels {
            let lw = (self.width >> level).max(1);
            let lh = (self.height >> level).max(1);
            let ld = (self.depth >> level).max(1);
            let blocks_x = u64::from(lw.div_ceil(bw));
            let blocks_y = u64::from(lh.div_ceil(bh));
            let row_bytes = blocks_x
                .checked_mul(block_bytes)
                .ok_or("image row byte footprint overflow")?;
            let slice_bytes = row_bytes
                .checked_mul(blocks_y)
                .ok_or("image slice byte footprint overflow")?;
            let mip_bytes = slice_bytes
                .checked_mul(u64::from(ld))
                .ok_or("image mip byte footprint overflow")?;
            one_layer_bytes = one_layer_bytes
                .checked_add(mip_bytes)
                .ok_or("image layer byte footprint overflow")?;
        }

        let total_bytes = one_layer_bytes
            .checked_mul(u64::from(self.array_layers))
            .and_then(|b| b.checked_mul(u64::from(self.samples)))
            .ok_or("image total byte footprint overflow")?;
        self.region_offset
            .checked_add(total_bytes)
            .ok_or("image region offset + size overflow")?;

        Ok(())
    }
}

/// Destroy an image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageDestroyPayload {
    /// The image to release.
    pub image_id: ResourceId,
}

/// Inline image write (tier-1 / debug path; see
/// `OP_GPU_IMAGE_WRITE`'s opcode docstring).
///
/// `pixels.len()` must equal `row_pitch × height` for the target
/// image. The host validates this and surfaces a
/// `ValidationErr` event on mismatch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageWritePayload {
    /// Target image.
    pub image_id: ResourceId,
    /// Bytes per row of pixels in `pixels`. Equal to
    /// `width * bytes_per_pixel` for tightly-packed input;
    /// callers may pad to alignment if needed.
    pub row_pitch: u32,
    /// Inline pixel data. The host treats this as RGBA8 if the
    /// image was created with an RGBA-class format. Other formats
    /// pass the bytes through unmodified.
    pub pixels: Vec<u8>,
}

/// Inline image sub-region write (`OP_GPU_IMAGE_WRITE_REGION`).
///
/// Patches the pixels inside `[dst_x..dst_x+width, dst_y..dst_y+height]`
/// of `image_id` with the supplied bytes. `pixels.len()` must equal
/// `row_pitch × height`. The image must already exist; the rest of
/// the image's pixels are untouched.
///
/// Primary use case: atrium-text incremental glyph atlas updates.
/// The text engine rasterises newly-cached glyphs into a stable
/// atlas slot and ships only the dirty sub-rect each frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageWriteRegionPayload {
    /// Target image.
    pub image_id: ResourceId,
    /// Top-left X of the destination rect in target pixels.
    pub dst_x: u32,
    /// Top-left Y.
    pub dst_y: u32,
    /// Width of the patched region.
    pub width: u32,
    /// Height of the patched region.
    pub height: u32,
    /// Bytes per row of `pixels`.
    pub row_pitch: u32,
    /// Inline pixel data (`row_pitch × height` bytes).
    pub pixels: Vec<u8>,
}

/// Vulkan image-view dimensionality tag for `OP_GPU_IMAGE_VIEW_CREATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum WireImageViewType {
    /// 2D texture view (`VK_IMAGE_VIEW_TYPE_2D`).
    #[default]
    Tex2D = 0,
    /// 2D array texture view (`VK_IMAGE_VIEW_TYPE_2D_ARRAY`).
    Tex2DArray = 1,
    /// Cube map texture view (`VK_IMAGE_VIEW_TYPE_CUBE`, 6 layers).
    Cube = 2,
    /// 3D texture view (`VK_IMAGE_VIEW_TYPE_3D`).
    Tex3D = 3,
    /// 1D texture view (`VK_IMAGE_VIEW_TYPE_1D`).
    Tex1D = 4,
    /// 1D array texture view (`VK_IMAGE_VIEW_TYPE_1D_ARRAY`).
    Tex1DArray = 5,
}

/// Client → server: create an image view over an existing image (`OP_GPU_IMAGE_VIEW_CREATE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageViewCreatePayload {
    /// Client-assigned image-view ID (`IdNamespace::IcdRuntime`).
    pub view_id: ResourceId,
    /// Backing image created via `OP_GPU_IMAGE_CREATE`.
    pub image_id: ResourceId,
    /// View dimensionality (`Tex2D`, `Tex2DArray`, `Cube`, or `Tex3D`).
    pub view_type: WireImageViewType,
    /// Vulkan `VkFormat` numeric value for this view (`0` inherits image format).
    pub format: u32,
    /// First mipmap level accessible to the view.
    pub base_mip_level: u32,
    /// Number of accessible mipmap levels (`>= 1`).
    pub level_count: u32,
    /// First array layer accessible to the view.
    pub base_array_layer: u32,
    /// Number of accessible array layers (`>= 1`, `6` for `Cube`).
    pub layer_count: u32,
    /// Component swizzle `[r, g, b, a]` encoded as `VkComponentSwizzle` raw enum values (`0` = identity).
    #[serde(default)]
    pub components: [u8; 4],
    /// `VkImageAspectFlags` raw value (`0` = inherit default aspect, `2` = depth, `4` = stencil).
    #[serde(default)]
    pub aspect_mask: u32,
}

/// Destroy an image view (`OP_GPU_IMAGE_VIEW_DESTROY`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageViewDestroyPayload {
    /// The image view to release.
    pub view_id: ResourceId,
}

// ───── Buffers ────────────────────────────────────────────────────

/// Client → server: create a buffer. ID pre-assigned; no response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferCreatePayload {
    /// Client-assigned ID.
    pub buffer_id: ResourceId,
    /// Memory region backing this buffer.
    pub backing_region: ResourceId,
    /// Byte offset within the backing region.
    pub region_offset: u64,
    /// Buffer size in bytes.
    pub size: u64,
    /// Usage flags. Encoded as VkBufferUsageFlags bitset.
    pub usage: u32,
}

/// Destroy a buffer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferDestroyPayload {
    /// The buffer to release.
    pub buffer_id: ResourceId,
}

/// Inline buffer-content write. Used during bring-up to seed
/// vertex / index data without going through guest memory
/// region import.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferWritePayload {
    /// Target buffer.
    pub buffer_id: ResourceId,
    /// Byte offset within the buffer.
    pub offset: u64,
    /// Bytes to copy.
    pub bytes: Vec<u8>,
}

/// Inline buffer-content read.  Symmetric to [`BufferWritePayload`].
/// Used by ICDs to implement `vkInvalidateMappedMemoryRanges` on
/// HOST_VISIBLE memory backed by a daemon-side buffer (e.g. an
/// SSBO that a compute pipeline wrote into).  Will move to shared
/// mapped backing regions in D5+.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferReadPayload {
    /// Source buffer.
    pub buffer_id: ResourceId,
    /// Byte offset within the buffer.
    pub offset: u64,
    /// Number of bytes to read.
    pub size: u64,
}

/// Response to a [`BufferReadPayload`].  On success `bytes.len()`
/// equals the request's `size`; on failure `bytes` is empty and
/// `diagnostic` describes the rejection (e.g. "buffer not
/// created on this session", "offset+size > buffer size", or a
/// backend-specific error like "backend does not support
/// buffer-read").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferReadResponse {
    /// Bytes read from the buffer.  Empty on error.
    pub bytes: Vec<u8>,
    /// Diagnostic on failure.  `None` on success.
    pub diagnostic: Option<String>,
}

/// Client → server: query the GPU virtual address of a buffer
/// (`OP_GPU_BUFFER_DEVICE_ADDRESS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferDeviceAddressPayload {
    /// Target buffer resource ID.
    pub buffer_id: ResourceId,
}

/// Server → client: response to [`BufferDeviceAddressPayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferDeviceAddressResponse {
    /// GPU virtual address of the buffer (0 if unavailable/invalid).
    pub address: u64,
}

// ───── Samplers ───────────────────────────────────────────────────

/// Client → server: create a sampler. ID pre-assigned; no response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplerCreatePayload {
    /// Client-assigned ID.
    pub sampler_id: ResourceId,
    /// Min/mag filter modes. Encoded as VkFilter values.
    pub min_filter: u8,
    /// Min/mag filter modes.
    pub mag_filter: u8,
    /// Mipmap filter mode. Encoded as VkSamplerMipmapMode.
    pub mip_filter: u8,
    /// U/V/W address modes. Encoded as VkSamplerAddressMode each.
    pub address_modes: [u8; 3],
    /// Anisotropy level (0 = disabled).
    pub max_anisotropy: f32,
    /// Mip level clamps.
    pub min_lod: f32,
    /// Mip level clamps.
    pub max_lod: f32,
    /// Depth-comparison enable (`VkSamplerCreateInfo::
    /// compareEnable`).  `#[serde(default)]` so older
    /// clients that omit it decode as `false`.
    #[serde(default)]
    pub compare_enable: u8,
    /// Depth-comparison op (`VkCompareOp` wire value).
    #[serde(default)]
    pub compare_op: u32,
    /// Mip LOD bias (`VkSamplerCreateInfo::mipLodBias`).
    #[serde(default)]
    pub lod_bias: f32,
    /// Border color preset (`VkBorderColor` wire value).
    #[serde(default)]
    pub border_color: u32,
    /// Non-zero for `VK_TRUE` unnormalized coordinates.
    #[serde(default)]
    pub unnormalized_coords: u8,
    /// True when `VK_SAMPLER_CREATE_NON_SEAMLESS_CUBE_MAP_BIT_EXT` is set.
    #[serde(default)]
    pub non_seamless_cube_map: bool,
}

/// Destroy a sampler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SamplerDestroyPayload {
    /// The sampler to release.
    pub sampler_id: ResourceId,
}

// ───── Shaders ────────────────────────────────────────────────────

/// Client → server: resolve a shader by content hash + target backend.
/// Returns immediately with a shader_id on cache hit; on miss the
/// response carries `ShaderResolveStatus::NotCached`, prompting the
/// client to follow up with `OP_GPU_SHADER_UPLOAD`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShaderResolvePayload {
    /// SHA-256 of the shader bytecode (SPIR-V or NIR).
    pub bytecode_hash: [u8; 32],
    /// Bytecode encoding.
    pub kind: ShaderKind,
    /// Target backend (matches the handshake's reported backend
    /// except in rare cross-backend resolves; defaults to the
    /// connection's negotiated backend).
    pub backend: BackendId,
}

/// Server → client: resolve response. ID is `None` on cache miss.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShaderResolveResponse {
    /// Echoes the requested hash for client correlation.
    pub bytecode_hash: [u8; 32],
    /// Status of the resolve attempt.
    pub status: ShaderResolveStatus,
    /// On Hit, the resolved shader_id the client uses in
    /// subsequent `OP_GPU_PIPELINE_CREATE`. Unused on Miss.
    pub shader_id: Option<ResourceId>,
}

/// Whether the host had a cached compiled binary for this hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ShaderResolveStatus {
    /// Host has the compiled binary; `shader_id` is valid.
    Hit  = 1,
    /// Host doesn't have it. Client should follow up with
    /// `OP_GPU_SHADER_UPLOAD` carrying the bytecode.
    Miss = 2,
}

/// Bytecode encoding for shader upload / resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ShaderKind {
    /// Khronos SPIR-V bytecode.
    SpirV = 1,
    /// Mesa NIR (serialised form). Faster on the host side
    /// because no SPIR-V → NIR pass is required.
    Nir   = 2,
}

/// Client → server: upload bytecode for a previously-missed shader.
/// Slow path; should be rare for shipped apps because atrium-pkg's
/// install hook pre-warms via Tessera.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShaderUploadPayload {
    /// SHA-256 of the bytecode. Host verifies on receipt.
    pub bytecode_hash: [u8; 32],
    /// Encoding.
    pub kind: ShaderKind,
    /// Target backend.
    pub backend: BackendId,
    /// The bytecode itself, inline.
    pub bytecode: Vec<u8>,
}

/// Server → client: upload result. Carries the resolved shader_id
/// on success, or a sandbox-rejection diagnostic on failure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShaderUploadResponse {
    /// Echoes the requested hash.
    pub bytecode_hash: [u8; 32],
    /// Resolved shader_id, or `None` if compilation/sandbox failed.
    pub shader_id: Option<ResourceId>,
    /// Diagnostic message on failure (empty on success).
    pub diagnostic: String,
}

// ───── Pipelines ──────────────────────────────────────────────────

/// Client → server: create a pipeline. ID pre-assigned; no response.
/// Pipeline state is encoded inline; shader references are by ID.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineCreatePayload {
    /// Client-assigned ID.
    pub pipeline_id: ResourceId,
    /// Pipeline kind.
    pub kind: PipelineKind,
    /// Resolved shader IDs (from `OP_GPU_SHADER_RESOLVE`).
    /// For graphics pipelines this is `[vertex, fragment, ...]`;
    /// for compute, a single-element vector.
    pub shaders: Vec<ResourceId>,
    /// Opaque, backend-aware state blob — encoded by the client's
    /// pipeline-state encoder. The host endpoint understands this
    /// for its specific backend (e.g., MTLRenderPipelineDescriptor
    /// equivalent for MoltenVK).
    pub state_blob: Vec<u8>,
}

/// Pipeline kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PipelineKind {
    /// Graphics pipeline (vertex + fragment, optionally + geometry/tess).
    Graphics = 1,
    /// Compute pipeline.
    Compute  = 2,
    /// Ray-tracing pipeline.
    RayTracing = 3,
}

/// Destroy a pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineDestroyPayload {
    /// The pipeline to release.
    pub pipeline_id: ResourceId,
}

// ───── Acceleration structures & ray tracing ──────────────────────

/// Kind of Vulkan acceleration structure (`VkAccelerationStructureTypeKHR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum AccelerationStructureKind {
    /// Top-level acceleration structure (`VK_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL_KHR`).
    TopLevel = 0,
    /// Bottom-level acceleration structure (`VK_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL_KHR`).
    BottomLevel = 1,
    /// Generic acceleration structure (`VK_ACCELERATION_STRUCTURE_TYPE_GENERIC_KHR`).
    Generic = 2,
}

/// Client → server: create an acceleration structure (`OP_GPU_AS_CREATE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsCreatePayload {
    /// Client-assigned ID for the acceleration structure.
    pub as_id: ResourceId,
    /// Storage buffer backing this acceleration structure.
    pub buffer_id: ResourceId,
    /// Byte offset within `buffer_id`.
    pub offset: u64,
    /// Storage byte size for the acceleration structure.
    pub size: u64,
    /// Acceleration structure kind (TLAS / BLAS / Generic).
    pub kind: AccelerationStructureKind,
    /// `VkAccelerationStructureCreateFlagsKHR` bitmask.
    pub create_flags: u32,
}

/// Server → client: response to [`AsCreatePayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsCreateResponse {
    /// Echoes the created acceleration structure ID.
    pub as_id: ResourceId,
    /// GPU virtual address assigned to the acceleration structure (0 on failure).
    pub device_address: u64,
}

/// Client → server: destroy an acceleration structure (`OP_GPU_AS_DESTROY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsDestroyPayload {
    /// The acceleration structure to release.
    pub as_id: ResourceId,
}

/// Per-geometry sizing summary for [`AsBuildSizesPayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsBuildGeometryDesc {
    /// `VkGeometryTypeKHR` (0 = Triangles, 1 = Aabbs, 2 = Instances).
    pub geometry_type: u32,
    /// `VkGeometryFlagsKHR` bitmask.
    pub flags: u32,
    /// Maximum primitive count for this geometry (`pMaxPrimitiveCounts[i]`).
    pub max_primitive_count: u32,
    /// Maximum vertex index + 1 for triangle geometries (`maxVertex`).
    pub max_vertex: u32,
    /// `VkFormat` for vertex positions (0 if not triangles).
    pub vertex_format: u32,
    /// `VkIndexType` for triangle indices (`VK_INDEX_TYPE_NONE_KHR` if unindexed).
    pub index_type: u32,
}

/// Client → server: query required storage and scratch sizes for an
/// acceleration structure build (`OP_GPU_AS_BUILD_SIZES`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsBuildSizesPayload {
    /// Target acceleration structure kind.
    pub kind: AccelerationStructureKind,
    /// `VkBuildAccelerationStructureFlagsKHR`.
    pub build_flags: u32,
    /// `VkAccelerationStructureBuildTypeKHR` (0 = Host, 1 = Device, 2 = HostOrDevice).
    pub build_type: u32,
    /// Per-geometry sizing descriptors.
    pub geometries: Vec<AsBuildGeometryDesc>,
}

/// Server → client: response to [`AsBuildSizesPayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsBuildSizesResponse {
    /// Minimum storage buffer bytes required for the acceleration structure.
    pub acceleration_structure_size: u64,
    /// Scratch buffer bytes required for an in-place update.
    pub update_scratch_size: u64,
    /// Scratch buffer bytes required for a full build.
    pub build_scratch_size: u64,
}

/// One shader stage in a [`RtPipelineCreatePayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtShaderStageDesc {
    /// `VkShaderStageFlagBits` (Raygen, AnyHit, ClosestHit, Miss, Intersection, Callable).
    pub stage: u32,
    /// Resolved daemon shader ID.
    pub shader_id: ResourceId,
    /// Entry-point name (e.g. `"main"`).
    pub entry_point: String,
    /// Specialization constant `(constant_id, value)` overrides.
    pub spec_overrides: Vec<(u32, u32)>,
}

/// One shader group in a [`RtPipelineCreatePayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtShaderGroupDesc {
    /// `VkRayTracingShaderGroupTypeKHR` (0 = General, 1 = TrianglesHitGroup, 2 = ProceduralHitGroup).
    pub group_type: u32,
    /// Stage index for General (raygen/miss/callable), or `u32::MAX` (`VK_SHADER_UNUSED_KHR`).
    pub general_shader: u32,
    /// Stage index for ClosestHit, or `u32::MAX`.
    pub closest_hit_shader: u32,
    /// Stage index for AnyHit, or `u32::MAX`.
    pub any_hit_shader: u32,
    /// Stage index for Intersection, or `u32::MAX`.
    pub intersection_shader: u32,
}

/// Client → server: create a ray-tracing pipeline (`OP_GPU_RT_PIPELINE_CREATE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtPipelineCreatePayload {
    /// Client-assigned pipeline ID.
    pub pipeline_id: ResourceId,
    /// `VkPipelineCreateFlags`.
    pub flags: u32,
    /// Shader stages referenced by `groups`.
    pub stages: Vec<RtShaderStageDesc>,
    /// Shader groups (RayGen, Miss, HitGroup, Callable).
    pub groups: Vec<RtShaderGroupDesc>,
    /// Maximum ray recursion depth (`maxPipelineRayRecursionDepth`).
    pub max_ray_recursion_depth: u32,
    /// Backend-specific optional state blob.
    pub state_blob: Vec<u8>,
    /// Enable `robustBufferAccess` / `robustBufferAccess2` bounds checking across RT shaders.
    #[serde(default)]
    pub robust_buffer_access: bool,
}

/// Server → client: response to [`RtPipelineCreatePayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtPipelineCreateResponse {
    /// Echoes the pipeline ID.
    pub pipeline_id: ResourceId,
    /// `true` if creation succeeded.
    pub ok: bool,
    /// Diagnostic message on failure.
    pub diagnostic: Option<String>,
}

/// Client → server: query packed SBT shader group handles
/// (`OP_GPU_RT_SHADER_GROUP_HANDLES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtShaderGroupHandlesPayload {
    /// Target ray-tracing pipeline ID.
    pub pipeline_id: ResourceId,
    /// Index of the first shader group.
    pub first_group: u32,
    /// Number of consecutive shader groups.
    pub group_count: u32,
}

/// Server → client: response to [`RtShaderGroupHandlesPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtShaderGroupHandlesResponse {
    /// Packed shader group handle bytes (`group_count * handle_size`).
    pub handles: Vec<u8>,
    /// Stride in bytes of each handle.
    pub handle_size: u32,
    /// Diagnostic on error; `None` on success.
    pub diagnostic: Option<String>,
}

// ───── Query pools ────────────────────────────────────────────────

/// Maximum number of queries permitted in a single query pool.
pub const MAX_QUERY_POOL_COUNT: u32 = 4096;

/// Kind of GPU query in a query pool (`VkQueryType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum QueryType {
    /// Occlusion query (`VK_QUERY_TYPE_OCCLUSION`).
    Occlusion = 0,
    /// Timestamp query (`VK_QUERY_TYPE_TIMESTAMP`).
    Timestamp = 1,
    /// Acceleration structure compacted byte size (`VK_QUERY_TYPE_ACCELERATION_STRUCTURE_COMPACTED_SIZE_KHR`).
    AccelerationStructureCompactedSize = 2,
    /// Acceleration structure serialized byte size (`VK_QUERY_TYPE_ACCELERATION_STRUCTURE_SERIALIZATION_SIZE_KHR`).
    AccelerationStructureSerializationSize = 3,
    /// Acceleration structure build/current byte size (`VK_QUERY_TYPE_ACCELERATION_STRUCTURE_SIZE_KHR`).
    AccelerationStructureSize = 4,
    /// Serialized TLAS BLAS-pointer count (`VK_QUERY_TYPE_ACCELERATION_STRUCTURE_SERIALIZATION_BOTTOM_LEVEL_POINTERS_KHR`).
    AccelerationStructureSerializationBottomLevelPointers = 5,
}

impl QueryType {
    /// Convert a wire tag (`u32`) to a `QueryType`.
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Occlusion),
            1 => Some(Self::Timestamp),
            2 => Some(Self::AccelerationStructureCompactedSize),
            3 => Some(Self::AccelerationStructureSerializationSize),
            4 => Some(Self::AccelerationStructureSize),
            5 => Some(Self::AccelerationStructureSerializationBottomLevelPointers),
            _ => None,
        }
    }
}

/// Client → server: create a GPU query pool (`OP_GPU_QUERY_POOL_CREATE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPoolCreatePayload {
    /// Client-assigned ID for this query pool.
    pub pool_id: ResourceId,
    /// Query type (`Occlusion` or `Timestamp`).
    pub query_type: QueryType,
    /// Number of queries in the pool (`1..=MAX_QUERY_POOL_COUNT`).
    pub query_count: u32,
}

/// Client → server: destroy a GPU query pool (`OP_GPU_QUERY_POOL_DESTROY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPoolDestroyPayload {
    /// The query pool to release.
    pub pool_id: ResourceId,
}

/// Client → server: host-reset a range of queries in a query pool
/// (`OP_GPU_QUERY_POOL_RESET`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPoolResetPayload {
    /// Target query pool ID.
    pub pool_id: ResourceId,
    /// First query slot index to reset.
    pub first_query: u32,
    /// Number of consecutive query slots to reset.
    pub query_count: u32,
}

/// Client → server: read back query pool results (`OP_GPU_QUERY_POOL_RESULTS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPoolResultsPayload {
    /// Target query pool ID.
    pub pool_id: ResourceId,
    /// First query slot index to read.
    pub first_query: u32,
    /// Number of consecutive query slots to read.
    pub query_count: u32,
    /// `VkQueryResultFlags` bitmask (64-bit, wait, with-availability, partial).
    pub flags: u32,
}

/// Server → client: response to [`QueryPoolResultsPayload`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPoolResultsResponse {
    /// `true` if all requested query results are ready, `false` otherwise.
    pub ready: bool,
    /// Per-query result values.
    pub values: Vec<u64>,
    /// Per-query availability flags (`0` = unavailable, `1` = available).
    pub availability: Vec<u64>,
}

// ───── Fences ─────────────────────────────────────────────────────

/// Client → server: create a fence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FenceCreatePayload {
    /// Client-assigned ID.
    pub fence_id: ResourceId,
}

/// Destroy a fence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FenceDestroyPayload {
    /// The fence to release.
    pub fence_id: ResourceId,
}

// ───── Frame submit + wait ────────────────────────────────────────

/// Client → server: submit a frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitFramePayload {
    /// Fence to signal when the frame's commands complete.
    pub fence_id: ResourceId,
    /// Monotonic client-assigned ordering counter. Host uses it for
    /// in-order processing within a connection.
    pub timeline: u64,
    /// The packed frame command stream. Records framed by the
    /// `frame` module's [`FrameBuilder`].
    pub command_buf: Vec<u8>,
}

/// Client → server: wait for a fence with an optional timeout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitFencePayload {
    /// The fence to wait on.
    pub fence_id: ResourceId,
    /// Maximum wait time. 0 = poll, `u64::MAX` = block indefinitely.
    pub timeout_ns: u64,
}

/// Server → client: wait result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitFenceResponse {
    /// Echoes the queried fence_id.
    pub fence_id: ResourceId,
    /// `true` if the fence is signalled, `false` if the timeout
    /// expired with the fence still unsignalled.
    pub signalled: bool,
}

// ───── Surface share ──────────────────────────────────────────────

/// Client → server: hand frescod a reference to an image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareSurfacePayload {
    /// The image to share.
    pub image_id: ResourceId,
    /// Tag identifying what the surface is for (debug / UX).
    pub purpose: String,
}

/// Server → client: share response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareSurfaceResponse {
    /// Token the client passes to frescod via fresco-protocol's
    /// `slot_set_texture` mechanism. The token is opaque to the
    /// client; frescod knows how to redeem it for the underlying
    /// image.
    pub share_token: [u8; 32],
}

/// Client → server: present a rendered swapchain image to a
/// Fresco surface. Fire-and-forget. The host endpoint routes the
/// image's pixels through to the surface's per-window
/// `WindowSurface` (per `aqueduct-gpu.md` §7.1.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresentPayload {
    /// Source image (a VkImage from the app's swapchain ring,
    /// already registered as an ICD-runtime ResourceId).
    pub image_id: ResourceId,
    /// Opaque Fresco surface id the swapchain was created
    /// against. The daemon resolves this through its own
    /// surface→window map.
    pub surface_id: u64,
    /// Monotonic frame number for diagnostics. Lets the daemon
    /// detect dropped/coalesced presents.
    pub frame_id: u64,
}

// ───── Bundle lifecycle ───────────────────────────────────────────

/// Client → server: load a third-party bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleLoadPayload {
    /// CAS hash of the bundle manifest. Pre-warmed in Tessera by
    /// atrium-pkg's install hook; transitively references each
    /// declared shader hash.
    pub manifest_cas_hash: [u8; 32],
    /// Client-provided bundle name (for diagnostics).
    pub display_name: String,
}

/// Server → client: bundle load response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleLoadResponse {
    /// Echoes the manifest hash.
    pub manifest_cas_hash: [u8; 32],
    /// The namespace assigned to this bundle's resources (0x1..=0xE),
    /// or `None` if the load failed. Failures are surfaced via
    /// `OP_GPU_BUNDLE_LOAD_ERR` events first.
    pub bundle_namespace: Option<u8>,
}

/// Client → server: unload a bundle. All resources in the bundle's
/// namespace are immediately invalid after this op.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleUnloadPayload {
    /// The bundle's namespace tag (from `BundleLoadResponse`).
    pub bundle_namespace: u8,
}

// ───── Async events (server → client) ─────────────────────────────

/// Server → client: a fence is signalled. Sent out-of-band; clients
/// can poll via `OP_GPU_WAIT_FENCE` or listen for these.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FenceSignaledEvent {
    /// The signalled fence.
    pub fence_id: ResourceId,
    /// Timeline value of the frame that signalled this fence
    /// (matches `SubmitFramePayload::timeline`).
    pub timeline: u64,
}

/// Server → client: device-lost notification. All resources on
/// this connection are invalid; client must reconnect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceLostEvent {
    /// Diagnostic explaining the cause.
    pub diagnostic: String,
}

/// Server → client: validation failure for a previously-submitted
/// fire-and-forget op. The offending op and resource are identified
/// so the ICD can map back to a Vulkan error return.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationErrEvent {
    /// The wire opcode (`OP_GPU_*`) that failed.
    pub opcode: u16,
    /// The resource ID involved, if any.
    pub resource_id: Option<ResourceId>,
    /// Diagnostic message.
    pub diagnostic: String,
}

/// Server → client: per-resource validation failure during
/// `OP_GPU_BUNDLE_LOAD`. The bundle load response itself may
/// still succeed if subsequent resources validate; clients aggregate
/// these events with the load response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleLoadErrEvent {
    /// The bundle being loaded (manifest hash).
    pub manifest_cas_hash: [u8; 32],
    /// The local bundle resource ID that failed validation.
    pub bundle_local_id: u32,
    /// Diagnostic.
    pub diagnostic: String,
}

#[cfg(test)]
mod tests {
    use super::QueryType;

    #[test]
    fn query_type_from_u32_covers_as_size() {
        assert_eq!(QueryType::from_u32(4), Some(QueryType::AccelerationStructureSize));
        assert_eq!(
            QueryType::from_u32(5),
            Some(QueryType::AccelerationStructureSerializationBottomLevelPointers)
        );
        assert_eq!(QueryType::from_u32(6), None);
    }
}
