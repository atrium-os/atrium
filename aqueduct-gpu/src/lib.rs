//! # aqueduct-gpu — GPU dispatch protocol for Atrium
//!
//! Wire-format types and a guest-side frame builder for the GPU
//! opcode class (`CLASS_GPU = 9`) on the aqueduct envelope transport.
//! Shared by both ends:
//!
//! - **Guest-side**: linked into `aqueduct-gpu-client` (used by
//!   frescod's renderer) and `atrium-vk-icd` (used by Vulkan apps).
//!   Records frames into a [`FrameBuilder`] and produces wire bytes
//!   for `OP_GPU_SUBMIT_FRAME`.
//! - **Host-side**: linked into `aqueduct-gpu-host` (the macOS
//!   daemon during bring-up) and the atrium-gpu kmod path (in D5+
//!   native HW). Decodes incoming envelopes and dispatches the frame
//!   command stream to the underlying backend.
//!
//! ## Design references
//!
//! - Protocol design + opcode tables: `docs/spec/aqueduct-gpu.md`
//! - Aqueduct envelope mechanics: `docs/spec/aqueduct.md`
//! - Trust boundaries + sandbox primitives:
//!   `docs/spec/aqueduct-gpu.md` §11 (universal sandbox) and §12
//!   (trust boundaries and threat model).
//!
//! ## Crate layout
//!
//! - [`opcodes`] — `OP_GPU_*` opcode constants for the envelope layer
//!   and `FOP_*` frame-op constants for the in-stream command framing.
//! - [`ids`] — partitioned u32 resource ID namespace
//!   (built-in / bundle / ICD-runtime tags).
//! - [`payloads`] — typed payload structs for each envelope-level op,
//!   serialised via postcard (matching `fresco-protocol`).
//! - [`frame`] — [`FrameBuilder`] for accumulating in-frame `FOP_*`
//!   records into a single byte buffer, ready to be wrapped in
//!   `OP_GPU_SUBMIT_FRAME`.
//! - [`tiling`] — tiled image footprints the driver and executor share.
//! - [`backends`] — backend identification (RDNA3, Gen12LP,
//!   Ampere-SM86, M-series-Apple7, atrium-gpu-v1, …) used by
//!   `OP_GPU_HANDSHAKE` and `OP_GPU_SHADER_RESOLVE`.
//!
//! ## Stability
//!
//! Phase 1 of the aqueduct-gpu implementation. Wire layout is the
//! design committed in `docs/spec/aqueduct-gpu.md`; expect minor
//! schema evolution as the host endpoint + frescod migration land.
//! Versioning per `aqueduct.md` §5 — the `OP_GPU_HANDSHAKE` exchange
//! is the negotiation point.

#![deny(missing_docs)]

pub mod backends;
pub mod blit;
pub mod frame;
pub mod ids;
pub mod opcodes;
pub mod payloads;
pub mod pipeline;
pub mod tiling;

pub use backends::{
    BackendId, BackendProfile, GpuVendor,
    DEPTH_FMT_D16_UNORM, DEPTH_FMT_D24_UNORM_S8_UINT, DEPTH_FMT_D32_SFLOAT,
    DEPTH_FMT_D32_SFLOAT_S8_UINT, MAX_PROFILE_ARCH_NAME_BYTES, MAX_PROFILE_IR_SUMMARY_BYTES,
};
pub use frame::{
    FrameBuilder, FrameDecoder, FrameDecodeError,
    FrameBodyError,
    DrawCmd, DrawIndexedCmd, DrawIndexedIndirectCmd, BindDepthAttachmentCmd,
    BindVertexBufCmd, BindIndexBufCmd, DispatchCmd, IndexType, SetViewportCmd,
    SetScissorCmd,
    DescriptorWrite, BindDescriptorsCmd, BindDescriptorArrayCmd,
    MAX_DESCRIPTOR_ARRAY_WRITES,
    DrawIndirectCountCmd, DrawIndexedIndirectCountCmd,
    MAX_MULTI_DRAW_COUNT, MultiDrawItem, DrawMultiCmd, MultiDrawIndexedItem, DrawMultiIndexedCmd,
    MAX_SET_VERTEX_BINDINGS, MAX_SET_VERTEX_ATTRS, SetVertexBindingItem, SetVertexAttrItem, SetVertexInputCmd,
    ResetQueryPoolCmd, WriteTimestampCmd, BeginQueryCmd, EndQueryCmd,
    CopyQueryPoolResultsCmd,
    BufferCopyRegion, CopyBufferCmd,
    ImageSubresourceLayers, ImageCopyRegion, CopyImageCmd,
    ClearAttachment, ClearRect, ClearAttachmentsCmd,
    ResolveImageRegion, ResolveImageCmd, MAX_RESOLVE_REGIONS,
    DispatchBaseCmd, ImageSubresourceRangeWire, ClearColorImageCmd,
    ClearDepthStencilImageCmd, UpdateBufferCmd, SetBlendConstantsCmd,
    MAX_CLEAR_RANGES, MAX_UPDATE_BUFFER_BYTES,
    SetViewIndexCmd, SetEventCmd, ResetEventCmd, WaitEventsCmd, MAX_WAIT_EVENTS,
    BuildAsGeometry, BuildAsRangeInfo, BuildAsEntry, BuildAccelerationStructuresCmd,
    StridedDeviceAddressRegion, TraceRaysCmd, TraceRaysIndirectCmd, TraceRaysIndirect2Cmd,
    CopyAccelerationStructureCmd, CopyAccelerationStructureToMemoryCmd,
    WriteAccelerationStructuresPropertiesCmd,
    DESCRIPTOR_TYPE_SAMPLER, DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER,
    DESCRIPTOR_TYPE_SAMPLED_IMAGE, DESCRIPTOR_TYPE_STORAGE_IMAGE,
    DESCRIPTOR_TYPE_UNIFORM_TEXEL_BUFFER, DESCRIPTOR_TYPE_STORAGE_TEXEL_BUFFER,
    DESCRIPTOR_TYPE_UNIFORM_BUFFER, DESCRIPTOR_TYPE_STORAGE_BUFFER,
    DESCRIPTOR_TYPE_UNIFORM_BUFFER_DYNAMIC, DESCRIPTOR_TYPE_STORAGE_BUFFER_DYNAMIC,
    DESCRIPTOR_TYPE_ACCELERATION_STRUCTURE_KHR,
};
pub use ids::{IdNamespace, ResourceId, BUNDLE_NAMESPACE_RANGE,
               BUILTIN_NAMESPACE, ICD_RUNTIME_NAMESPACE};
pub use opcodes::{
    OP_GPU_HANDSHAKE,
    OP_GPU_MEMORY_CREATE, OP_GPU_MEMORY_DESTROY, OP_GPU_MEMORY_MAP_FD,
    OP_GPU_IMAGE_CREATE, OP_GPU_IMAGE_DESTROY,
    OP_GPU_IMAGE_VIEW_CREATE, OP_GPU_IMAGE_VIEW_DESTROY,
    OP_GPU_BUFFER_CREATE, OP_GPU_BUFFER_DESTROY, OP_GPU_BUFFER_WRITE,
    OP_GPU_BUFFER_READ, OP_GPU_BUFFER_DEVICE_ADDRESS,
    OP_GPU_SAMPLER_CREATE, OP_GPU_SAMPLER_DESTROY,
    OP_GPU_SHADER_RESOLVE, OP_GPU_SHADER_UPLOAD,
    OP_GPU_PIPELINE_CREATE, OP_GPU_PIPELINE_DESTROY,
    OP_GPU_FENCE_CREATE, OP_GPU_FENCE_DESTROY,
    OP_GPU_AS_CREATE, OP_GPU_AS_DESTROY, OP_GPU_AS_BUILD_SIZES,
    OP_GPU_RT_PIPELINE_CREATE, OP_GPU_RT_SHADER_GROUP_HANDLES,
    OP_GPU_QUERY_POOL_CREATE, OP_GPU_QUERY_POOL_DESTROY,
    OP_GPU_QUERY_POOL_RESET, OP_GPU_QUERY_POOL_RESULTS,
    OP_GPU_SUBMIT_FRAME, OP_GPU_WAIT_FENCE,
    OP_GPU_SHARE_SURFACE,
    OP_GPU_BUNDLE_LOAD, OP_GPU_BUNDLE_UNLOAD,
    OP_GPU_FENCE_SIGNALED, OP_GPU_DEVICE_LOST,
    OP_GPU_VALIDATION_ERR, OP_GPU_BUNDLE_LOAD_ERR,
    FrameOp,
};
pub use payloads::*;
pub use pipeline::{
    Tier2BlendFactor, Tier2BlendOp, Tier2BlendState, Tier2LogicOp,
    Tier2CompareOp, Tier2ComputeStateBlob, Tier2CullMode,
    Tier2DepthState, Tier2FrontFace, Tier2PipelineStateBlob,
    Tier2PrimitiveTopology, Tier2PolygonMode, Tier2RasterState, Tier2StencilOp,
    Tier2StencilOpState, Tier2StencilState, VertexAttributeDesc,
    VertexBindingDesc, VertexFormat, VertexInputState,
};

/// Re-exported from `aqueduct` for convenience: GPU dispatch class.
pub const CLASS_GPU: u8 = aqueduct::classes::CLASS_GPU;
