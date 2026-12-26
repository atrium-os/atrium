//! Opcode constants for `CLASS_GPU` (envelope-level) and frame-ops
//! (in-stream framing inside `OP_GPU_SUBMIT_FRAME`).
//!
//! Source of truth for the wire numbers. Any change here must land
//! in lockstep with `docs/spec/aqueduct-gpu.md` §4.3 (envelope ops)
//! and §5.1 (frame ops).
//!
//! All envelope opcodes carry `CLASS_GPU = 9` in the envelope header;
//! the `op` u16 selects within this dictionary.
//!
//! All frame-op records inside a frame command stream carry their
//! own u16 opcode + u32 length header (see `FrameOp` + the
//! [`frame`](crate::frame) module).

// ───── Envelope-level opcodes (CLASS_GPU = 9) ─────────────────────

/// Initial capability + format-rules exchange. First op on every
/// connection. Reply carries the host's supported feature flags,
/// format-rules table, and backend identification used by
/// `OP_GPU_SHADER_RESOLVE`. See `docs/spec/aqueduct-gpu.md` §4.3.
pub const OP_GPU_HANDSHAKE:       u16 = 0x0001;

// ─── Resource lifecycle ──
//
// All `_CREATE` ops use pre-assigned IDs (see `ids` module):
// the client allocates a fresh ID within its connection namespace
// and sends fire-and-forget; the host validates as it processes.
// Validation failures propagate via `OP_GPU_VALIDATION_ERR` async
// events into the next fence wait.

/// Allocate a named shared-memory region on the host. The only
/// resource-create op that returns a response (carrying the import
/// token the kmod uses for `IOC_GPU_IMPORT_REGION`). All others
/// are fire-and-forget.
pub const OP_GPU_MEMORY_CREATE:   u16 = 0x0100;
/// Destroy a memory region. Implicit on connection close for all
/// of that connection's regions.
pub const OP_GPU_MEMORY_DESTROY:  u16 = 0x0101;
/// Ask for a CPU map fd of a host-visible region the executor backs with an
/// exportable BO of its own (`ATRIUM_VK_DIRECT_MAP=1`). Request/response:
/// `MemoryMapFdPayload` in, `Result<MemoryMapFdResponse, String>` out, with
/// one fd attached to an `Ok`. `Ok` without an fd is never sent; `Err`
/// means "use the copy path". At most one per region per session.
pub const OP_GPU_MEMORY_MAP_FD:   u16 = 0x0102;

/// Allocate an image with the given format, extent, usage. ID
/// pre-assigned by the client.
pub const OP_GPU_IMAGE_CREATE:    u16 = 0x0110;
/// Destroy an image.
pub const OP_GPU_IMAGE_DESTROY:   u16 = 0x0111;
/// Write pixel data directly into an image. The full payload
/// carries the bytes inline — there's no staging buffer.
///
/// **Tier-1 / debug path only.** Real GPU backends prefer
/// `OP_GPU_BUFFER_CREATE` + `FOP_COPY_BUF_TO_IMG` because the
/// staging buffer can be GPU-resident and the upload can pipeline
/// with rendering. This op carries the pixels in the aqueduct
/// envelope itself, which:
///
/// - works without Phase 1.5 kmod shared-memory support
/// - is bandwidth-inefficient for large textures
/// - is sufficient for tier-1 SW rendering and for small atlases
///   (icons, glyph atlases ≤ 16 KiB) where the buffer-staging
///   overhead would dominate
///
/// Fire-and-forget; failures surface as `OP_GPU_VALIDATION_ERR`
/// (image not found, byte count mismatch, etc.).
pub const OP_GPU_IMAGE_WRITE:     u16 = 0x0112;

/// Inline write of a sub-region of an existing image's pixels.
/// Used by atrium-text's server-side glyph rasteriser to patch
/// newly-rasterised glyphs into an atlas without re-uploading the
/// whole texture. Image must already exist via a prior
/// `OP_GPU_IMAGE_CREATE` (+ `OP_GPU_IMAGE_WRITE` for the initial
/// fill); this op only modifies the bytes inside the declared
/// `dst_rect`.
///
/// Bounds checks: `dst_x + width ≤ image.width`,
/// `dst_y + height ≤ image.height`, `pixels.len() = row_pitch × height`.
/// Failure surfaces as `OP_GPU_VALIDATION_ERR`.
pub const OP_GPU_IMAGE_WRITE_REGION: u16 = 0x0113;
/// Create an image view over an existing image (`vkCreateImageView`).
/// Payload: [`ImageViewCreatePayload`](crate::payloads::ImageViewCreatePayload).
pub const OP_GPU_IMAGE_VIEW_CREATE:  u16 = 0x0114;
/// Destroy an image view (`vkDestroyImageView`).
pub const OP_GPU_IMAGE_VIEW_DESTROY: u16 = 0x0115;

/// Allocate a buffer (vertex / index / uniform / storage).
pub const OP_GPU_BUFFER_CREATE:   u16 = 0x0120;
/// Destroy a buffer.
pub const OP_GPU_BUFFER_DESTROY:  u16 = 0x0121;
/// Inline write into a buffer. Mirrors `OP_GPU_IMAGE_WRITE`'s
/// shape: a `BufferWritePayload` carries the target buffer id,
/// the byte offset, and the bytes to copy. Used during bring-up
/// before guest memory-region import is wired; ICDs will move
/// to mapped backing regions in D5+.
pub const OP_GPU_BUFFER_WRITE:    u16 = 0x0122;
/// Inline read from a buffer.  Symmetric to `OP_GPU_BUFFER_WRITE`:
/// a `BufferReadPayload` carries the source buffer id, byte offset,
/// and size; the daemon responds with a `BufferReadResponse`
/// containing the bytes.  Used by ICDs to implement
/// `vkInvalidateMappedMemoryRanges` (pull daemon-side compute
/// output back into the client's mapped pointer).  Will move to
/// shared mapped backing regions in D5+.
pub const OP_GPU_BUFFER_READ:     u16 = 0x0123;
/// Query the GPU virtual address of a buffer (`vkGetBufferDeviceAddress`).
/// Request: [`BufferDeviceAddressPayload`](crate::payloads::BufferDeviceAddressPayload);
/// Response: [`BufferDeviceAddressResponse`](crate::payloads::BufferDeviceAddressResponse).
pub const OP_GPU_BUFFER_DEVICE_ADDRESS: u16 = 0x0124;

/// Allocate a sampler.
pub const OP_GPU_SAMPLER_CREATE:  u16 = 0x0130;
/// Destroy a sampler.
pub const OP_GPU_SAMPLER_DESTROY: u16 = 0x0131;

// ─── Shaders ──
//
// Two-phase: RESOLVE (cheap, by hash) is the warm path; UPLOAD is
// the cold fallback when atrium-pkg pre-warming missed.

/// Resolve a shader by content hash + target backend. Hit returns
/// a `shader_id` immediately; miss returns a "please upload" error
/// that prompts a follow-up `OP_GPU_SHADER_UPLOAD`. See
/// `aqueduct-gpu.md` §4.1.
pub const OP_GPU_SHADER_RESOLVE:  u16 = 0x0140;
/// Upload shader bytecode (SPIR-V or NIR) and compile to the
/// negotiated backend. Cold path — should be rare on shipped apps
/// since atrium-pkg's install hook pre-compiles everything (§4.2).
pub const OP_GPU_SHADER_UPLOAD:   u16 = 0x0141;

// ─── Pipelines ──

/// Create a pipeline from a state hash + resolved shader IDs.
/// Materialised host-side; the client can immediately reference
/// the pre-assigned `pipeline_id` in subsequent frame ops.
pub const OP_GPU_PIPELINE_CREATE: u16 = 0x0150;
/// Destroy a pipeline.
pub const OP_GPU_PIPELINE_DESTROY:u16 = 0x0151;

// ─── Fences ──

/// Create a frame-granular fence. The client passes its ID to
/// `OP_GPU_SUBMIT_FRAME`; the host signals it when the frame's
/// commands complete.
pub const OP_GPU_FENCE_CREATE:    u16 = 0x0160;
/// Destroy a fence.
pub const OP_GPU_FENCE_DESTROY:   u16 = 0x0161;

// ─── Acceleration structures & ray tracing ──

/// Create an acceleration structure backed by a buffer range
/// (`vkCreateAccelerationStructureKHR`). Returns `AsCreateResponse`
/// with its GPU virtual address.
pub const OP_GPU_AS_CREATE:       u16 = 0x0170;
/// Destroy an acceleration structure (`vkDestroyAccelerationStructureKHR`).
pub const OP_GPU_AS_DESTROY:      u16 = 0x0171;
/// Query storage and scratch buffer sizes for an acceleration
/// structure build (`vkGetAccelerationStructureBuildSizesKHR`).
pub const OP_GPU_AS_BUILD_SIZES:  u16 = 0x0172;

/// Create a ray-tracing pipeline (`vkCreateRayTracingPipelinesKHR`).
pub const OP_GPU_RT_PIPELINE_CREATE:      u16 = 0x0180;
/// Query packed shader group handles for a ray-tracing pipeline
/// (`vkGetRayTracingShaderGroupHandlesKHR`).
pub const OP_GPU_RT_SHADER_GROUP_HANDLES: u16 = 0x0181;

// ─── Query pools ──

/// Create a GPU query pool (`vkCreateQueryPool`).
/// Payload: [`QueryPoolCreatePayload`](crate::payloads::QueryPoolCreatePayload).
pub const OP_GPU_QUERY_POOL_CREATE:       u16 = 0x0190;
/// Destroy a GPU query pool (`vkDestroyQueryPool`).
/// Payload: [`QueryPoolDestroyPayload`](crate::payloads::QueryPoolDestroyPayload).
pub const OP_GPU_QUERY_POOL_DESTROY:      u16 = 0x0191;
/// Reset a range of queries in a query pool from the host (`vkResetQueryPool`).
/// Payload: [`QueryPoolResetPayload`](crate::payloads::QueryPoolResetPayload).
pub const OP_GPU_QUERY_POOL_RESET:        u16 = 0x0192;
/// Read back query pool results (`vkGetQueryPoolResults`).
/// Request: [`QueryPoolResultsPayload`](crate::payloads::QueryPoolResultsPayload);
/// Response: [`QueryPoolResultsResponse`](crate::payloads::QueryPoolResultsResponse).
pub const OP_GPU_QUERY_POOL_RESULTS:      u16 = 0x0193;

// ─── Frame submission + sync ──

/// Submit a complete frame command stream. The payload carries the
/// fence ID to signal on completion and the packed frame-op stream
/// (see [`FrameOp`] and the [`frame`](crate::frame) module).
/// Fire-and-forget; completion is signalled via the fence.
pub const OP_GPU_SUBMIT_FRAME:    u16 = 0x0200;
/// Wait (with timeout) for a fence to signal. Returns whether the
/// fence is currently signalled. Apps use this to map
/// `vkWaitForFences` and equivalent native-API constructs.
pub const OP_GPU_WAIT_FENCE:      u16 = 0x0201;

// ─── Composition / surface sharing ──

/// Hand frescod a reference to an image so it can be composed as
/// a textured rect in its scene. Returns an opaque share token
/// that the app passes to frescod via fresco-protocol's
/// `slot_set_texture` mechanism. The image stays GPU-resident;
/// only the handle traverses the wire.
pub const OP_GPU_SHARE_SURFACE:   u16 = 0x0210;

/// Client → server: present a rendered image to a Fresco surface.
/// Fired by `vkQueuePresentKHR` after the app's last frame for
/// that swapchain image. The host endpoint (today
/// frescod-aqueduct; native HW at D5+) routes the image's
/// pixels to the surface's per-window `WindowSurface` per
/// `aqueduct-gpu.md` §7.1.1. Fire-and-forget; ordering is
/// preserved by aqueduct-gpu's per-connection timeline.
pub const OP_GPU_PRESENT:         u16 = 0x0211;

// ─── Bundle lifecycle (third-party scene-graph extensions) ──

/// Load a third-party bundle into the host endpoint. Payload
/// references the manifest's CAS hash; transitively the manifest
/// references shader hashes pre-warmed in Tessera by atrium-pkg's
/// install pass. Host materialises all declared pipelines, render
/// passes, samplers; returns a fresh `bundle_namespace_id` (tag
/// 0x1..0xE) under which the bundle's resources are addressable.
pub const OP_GPU_BUNDLE_LOAD:     u16 = 0x0220;
/// Unload a previously-loaded bundle; the host releases all
/// resources in its namespace. See `aqueduct-gpu.md` §7.3.
pub const OP_GPU_BUNDLE_UNLOAD:   u16 = 0x0221;

// ─── Async events (server → client) ──
//
// Delivered to the client out-of-band of any specific request,
// surfaced into the next fence wait or poll.

/// A fence the client is waiting on has been signalled.
pub const OP_GPU_FENCE_SIGNALED:  u16 = 0x0301;
/// Device-lost event (analogue of VK_ERROR_DEVICE_LOST). All
/// resources on this connection are invalid; client must reconnect.
pub const OP_GPU_DEVICE_LOST:     u16 = 0x0302;
/// Validation failure for a previously-submitted fire-and-forget
/// op. Carries the offending op + resource ID + diagnostic message.
pub const OP_GPU_VALIDATION_ERR:  u16 = 0x0303;
/// Per-resource validation failure during `OP_GPU_BUNDLE_LOAD`.
/// Bundle load fails atomically only if any of these arrive before
/// the load response.
pub const OP_GPU_BUNDLE_LOAD_ERR: u16 = 0x0304;

// ───── In-stream frame ops ────────────────────────────────────────
//
// Records inside the byte buffer of `OP_GPU_SUBMIT_FRAME`. Each
// record has a fixed-size header (op:u16 + flags:u8 + _pad:u8 +
// length:u32 — 8 bytes total) followed by the op-specific body.
// See `aqueduct-gpu.md` §5.1.

/// In-frame operation kinds. Encoded as u16 in the frame command
/// stream's record header.
///
/// Closed wire vocabulary: third-party bundles do **not** extend
/// this enum. Bundle expressiveness flows through `FOP_BIND_PIPELINE`
/// referencing a bundle-shipped `pipeline_id`. See
/// `aqueduct-gpu.md` §3 (closed wire vocabulary principle).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameOp {
    /// Begin a render pass. Body: color_target_ids, depth_target_id,
    /// clear_values, viewport.
    BeginRenderPass = 0x0010,
    /// End the current render pass.
    EndRenderPass   = 0x0011,
    /// Bind a depth attachment for the current render pass.
    /// Optional follow-up to `BeginRenderPass` -- the guest's
    /// framebuffer carries a depth attachment as
    /// `attachments[1]` and the ICD emits this op after the
    /// color BeginRenderPass to wire it in. Body is
    /// `{ image_id: u32, clear_value: f32 }` (8 bytes).
    /// Tier-1 ignores unknown ops; tier-2 consumes this to
    /// persist depth across draws within and across passes.
    BindDepthAttachment = 0x0012,
    /// Bind the secondary colour attachments for MRT.  Body:
    /// `count: u32` followed by `count` × `image_id: u32`.
    /// These are colour attachments 1..N (attachment 0 is the
    /// render pass's primary `target_image_id`).  The FS
    /// writes Location L to colour attachment L; the daemon
    /// scatters per-Location.  Tier-1 ignores it.
    BindColorAttachments = 0x0013,

    /// Bind a pipeline (graphics or compute) by its resolved ID.
    BindPipeline    = 0x0020,
    /// Bind a descriptor set for the current pipeline.
    BindDescriptors = 0x0021,
    /// Bind a vertex buffer.
    BindVertexBuf   = 0x0022,
    /// Bind an index buffer.
    BindIndexBuf    = 0x0023,
    /// Bind a descriptor array slice (`BindDescriptorArrayCmd`).
    BindDescriptorArray = 0x0024,

    /// Set the viewport (dynamic state).
    SetViewport     = 0x0030,
    /// Set the scissor rectangle.
    SetScissor      = 0x0031,
    /// Inline push-constant data (≤ 128 bytes).
    PushConstants   = 0x0032,
    /// Set the dynamic cull mode (`vkCmdSetCullMode`).
    SetCullMode     = 0x0033,
    /// Set the dynamic front-face winding (`vkCmdSetFrontFace`).
    SetFrontFace    = 0x0034,
    /// Toggle the depth test (`vkCmdSetDepthTestEnable`).
    SetDepthTestEnable  = 0x0035,
    /// Toggle depth writes (`vkCmdSetDepthWriteEnable`).
    SetDepthWriteEnable = 0x0036,
    /// Pick the depth compare op (`vkCmdSetDepthCompareOp`).
    SetDepthCompareOp   = 0x0037,
    /// Switch primitive topology (`vkCmdSetPrimitiveTopology`).
    SetPrimitiveTopology = 0x0038,
    /// Toggle rasterizer discard
    /// (`vkCmdSetRasterizerDiscardEnable`).
    SetRasterizerDiscardEnable = 0x0039,
    /// Toggle the depth-bounds test
    /// (`vkCmdSetDepthBoundsTestEnable`).
    SetDepthBoundsTestEnable   = 0x003A,
    /// Set the depth-bounds range
    /// (`vkCmdSetDepthBounds`). Body is two f32s.
    SetDepthBounds             = 0x003B,
    /// Toggle the stencil test (`vkCmdSetStencilTestEnable`).
    /// 4-byte body = VkBool32.
    SetStencilTestEnable       = 0x0080,
    /// Set per-face stencil ops + compare
    /// (`vkCmdSetStencilOp`).  Body: face_mask u32, fail_op
    /// u32, pass_op u32, depth_fail_op u32, compare_op u32.
    SetStencilOp               = 0x0081,
    /// Set per-face stencil compare mask
    /// (`vkCmdSetStencilCompareMask`).  Body: face_mask u32,
    /// value u32.
    SetStencilCompareMask      = 0x0082,
    /// Set per-face stencil write mask
    /// (`vkCmdSetStencilWriteMask`).  Body: face_mask u32,
    /// value u32.
    SetStencilWriteMask        = 0x0083,
    /// Set per-face stencil reference value
    /// (`vkCmdSetStencilReference`).  Body: face_mask u32,
    /// value u32.
    SetStencilReference        = 0x0084,
    /// Toggle the depth-bias path
    /// (`vkCmdSetDepthBiasEnable`).  4-byte VkBool32.
    SetDepthBiasEnable         = 0x0085,
    /// Set the depth-bias values
    /// (`vkCmdSetDepthBias`).  Body: 3 f32s -- constant
    /// factor, clamp, slope factor.
    SetDepthBias               = 0x0086,
    /// Toggle the primitive-restart path
    /// (`vkCmdSetPrimitiveRestartEnable`).  4-byte VkBool32.
    SetPrimitiveRestartEnable  = 0x0087,
    /// Set dynamic blend constants (`vkCmdSetBlendConstants`).
    /// Body: four f32s `[R, G, B, A]` (16 bytes).
    SetBlendConstants          = 0x0088,
    /// Set active multiview index for subsequent draws.
    /// Body: `view_index: u32` (4 bytes).
    SetViewIndex               = 0x0089,

    /// Non-indexed draw.
    Draw            = 0x0040,
    /// Indexed draw.
    DrawIndexed     = 0x0041,
    /// Indirect-args draw.
    DrawIndirect    = 0x0042,
    /// Indirect-args indexed draw (`vkCmdDrawIndexedIndirect`).
    DrawIndexedIndirect = 0x0043,
    /// Indirect draw with count from buffer (`vkCmdDrawIndirectCount`).
    DrawIndirectCount = 0x0044,
    /// Indirect indexed draw with count from buffer (`vkCmdDrawIndexedIndirectCount`).
    DrawIndexedIndirectCount = 0x0045,
    /// Multi-draw non-indexed command (`vkCmdDrawMultiEXT`).
    DrawMulti = 0x0046,
    /// Multi-draw indexed command (`vkCmdDrawMultiIndexedEXT`).
    DrawMultiIndexed = 0x0047,
    /// Set per-attachment color write enables (`vkCmdSetColorWriteEnableEXT`).
    SetColorWriteEnable = 0x0048,
    /// Set dynamic vertex input bindings & attributes (`vkCmdSetVertexInputEXT`).
    SetVertexInput = 0x0049,
    /// Extended dynamic state 3 (`VK_EXT_extended_dynamic_state3`) & line stipple setter.
    /// Body: 1-byte sub-op tag (`EXT_DYN3_*`) followed by a fixed/bounded payload.
    SetExtDynState3 = 0x004A,

    /// Compute dispatch with explicit grid dimensions.
    Dispatch        = 0x0050,
    /// Compute dispatch with grid dims read from a buffer.
    DispatchIndirect= 0x0051,
    /// Compute dispatch with non-zero base workgroup offset (`vkCmdDispatchBase`).
    DispatchBase    = 0x0052,

    /// Copy from a buffer to an image.
    CopyBufToImg    = 0x0060,
    /// Copy from an image to a buffer.
    CopyImgToBuf    = 0x0061,
    /// Blit between images (with optional filter).
    Blit            = 0x0062,
    /// Fill a buffer range with a repeated u32 (`vkCmdFillBuffer`).
    /// Body: `buffer_id u32`, `offset u64`, `size u64`
    /// (`u64::MAX` = whole buffer from `offset`), `data u32`.
    FillBuffer      = 0x0063,
    /// Copy regions between two buffers (`vkCmdCopyBuffer`).
    CopyBuffer      = 0x0064,
    /// Copy regions between two images (`vkCmdCopyImage`).
    CopyImage       = 0x0065,
    /// Clear active render-pass / dynamic-rendering attachments
    /// (`vkCmdClearAttachments`).
    ClearAttachments = 0x0066,
    /// Resolve a multisampled image into a single-sampled image
    /// (`vkCmdResolveImage`).
    ResolveImage    = 0x0067,
    /// Clear a colour image across one or more subresource ranges
    /// (`vkCmdClearColorImage`).
    ClearColorImage = 0x0068,
    /// Clear a depth/stencil image across one or more subresource ranges
    /// (`vkCmdClearDepthStencilImage`).
    ClearDepthStencilImage = 0x0069,
    /// Inline buffer update (`vkCmdUpdateBuffer`).
    UpdateBuffer    = 0x006A,

    /// Pipeline-barrier between stages and resources.
    PipelineBarrier = 0x0070,
    /// Signal a GPU event (`vkCmdSetEvent`).
    /// Body: `event_id: u32`, `stage_mask: u64` (12 bytes).
    SetEvent        = 0x0078,
    /// Reset a GPU event (`vkCmdResetEvent`).
    /// Body: `event_id: u32`, `stage_mask: u64` (12 bytes).
    ResetEvent      = 0x0079,
    /// Wait for one or more GPU events (`vkCmdWaitEvents`).
    /// Body: `event_count: u32`, `src_stage_mask: u64`, `dst_stage_mask: u64`,
    /// followed by `event_count` × `u32` event IDs (bounded by `MAX_WAIT_EVENTS`).
    WaitEvents      = 0x007A,

    /// Split the frame for host work on the same queue: the host ends and
    /// submits the commands so far, runs its registered split callback with
    /// the body's `id: u32` (e.g. a Metal pass encoded on the queue the
    /// MoltenVK host exports), then records the rest of the frame into a
    /// new command buffer. Hosts without a callback ignore it.
    HostSplit       = 0x0090,

    /// Build or update acceleration structures (`vkCmdBuildAccelerationStructuresKHR`).
    BuildAccelerationStructures = 0x00A0,
    /// Dispatch ray-tracing shader grid (`vkCmdTraceRaysKHR`).
    TraceRays       = 0x00A1,
    /// Copy or compact an acceleration structure (`vkCmdCopyAccelerationStructureKHR`).
    CopyAccelerationStructure = 0x00A2,
    /// Write acceleration structure query properties (`vkCmdWriteAccelerationStructuresPropertiesKHR`).
    WriteAccelerationStructuresProperties = 0x00A3,
    /// Indirect ray-tracing dispatch (`vkCmdTraceRaysIndirectKHR`).
    TraceRaysIndirect = 0x00A4,
    /// Indirect ray-tracing dispatch v2 (`vkCmdTraceRaysIndirect2KHR`).
    TraceRaysIndirect2 = 0x00A5,
    /// Copy / serialize an acceleration structure to device memory (`vkCmdCopyAccelerationStructureToMemoryKHR`).
    CopyAccelerationStructureToMemory = 0x00A6,

    /// Reset a range of queries in a query pool (`vkCmdResetQueryPool`).
    ResetQueryPool  = 0x00B0,
    /// Write a GPU timestamp into a query slot (`vkCmdWriteTimestamp`).
    WriteTimestamp  = 0x00B1,
    /// Begin an occlusion or pipeline-statistics query (`vkCmdBeginQuery`).
    BeginQuery      = 0x00B2,
    /// End an active query (`vkCmdEndQuery`).
    EndQuery        = 0x00B3,
    /// Copy query pool results into a buffer (`vkCmdCopyQueryPoolResults`).
    CopyQueryPoolResults = 0x00B4,
}

impl FrameOp {
    /// Convert a wire u16 back to a `FrameOp`. Returns `None` for
    /// unknown values (which a host should treat as a fatal frame-
    /// stream parse error and convert into `OP_GPU_VALIDATION_ERR`).
    pub fn from_u16(v: u16) -> Option<Self> {
        Some(match v {
            0x0010 => FrameOp::BeginRenderPass,
            0x0011 => FrameOp::EndRenderPass,
            0x0012 => FrameOp::BindDepthAttachment,
            0x0013 => FrameOp::BindColorAttachments,
            0x0020 => FrameOp::BindPipeline,
            0x0021 => FrameOp::BindDescriptors,
            0x0022 => FrameOp::BindVertexBuf,
            0x0023 => FrameOp::BindIndexBuf,
            0x0024 => FrameOp::BindDescriptorArray,
            0x0030 => FrameOp::SetViewport,
            0x0031 => FrameOp::SetScissor,
            0x0032 => FrameOp::PushConstants,
            0x0033 => FrameOp::SetCullMode,
            0x0034 => FrameOp::SetFrontFace,
            0x0035 => FrameOp::SetDepthTestEnable,
            0x0036 => FrameOp::SetDepthWriteEnable,
            0x0037 => FrameOp::SetDepthCompareOp,
            0x0038 => FrameOp::SetPrimitiveTopology,
            0x0039 => FrameOp::SetRasterizerDiscardEnable,
            0x003A => FrameOp::SetDepthBoundsTestEnable,
            0x003B => FrameOp::SetDepthBounds,
            0x0080 => FrameOp::SetStencilTestEnable,
            0x0081 => FrameOp::SetStencilOp,
            0x0082 => FrameOp::SetStencilCompareMask,
            0x0083 => FrameOp::SetStencilWriteMask,
            0x0084 => FrameOp::SetStencilReference,
            0x0085 => FrameOp::SetDepthBiasEnable,
            0x0086 => FrameOp::SetDepthBias,
            0x0087 => FrameOp::SetPrimitiveRestartEnable,
            0x0088 => FrameOp::SetBlendConstants,
            0x0089 => FrameOp::SetViewIndex,
            0x0040 => FrameOp::Draw,
            0x0041 => FrameOp::DrawIndexed,
            0x0042 => FrameOp::DrawIndirect,
            0x0043 => FrameOp::DrawIndexedIndirect,
            0x0044 => FrameOp::DrawIndirectCount,
            0x0045 => FrameOp::DrawIndexedIndirectCount,
            0x0046 => FrameOp::DrawMulti,
            0x0047 => FrameOp::DrawMultiIndexed,
            0x0048 => FrameOp::SetColorWriteEnable,
            0x0049 => FrameOp::SetVertexInput,
            0x004A => FrameOp::SetExtDynState3,
            0x0050 => FrameOp::Dispatch,
            0x0051 => FrameOp::DispatchIndirect,
            0x0052 => FrameOp::DispatchBase,
            0x0060 => FrameOp::CopyBufToImg,
            0x0061 => FrameOp::CopyImgToBuf,
            0x0062 => FrameOp::Blit,
            0x0063 => FrameOp::FillBuffer,
            0x0064 => FrameOp::CopyBuffer,
            0x0065 => FrameOp::CopyImage,
            0x0066 => FrameOp::ClearAttachments,
            0x0067 => FrameOp::ResolveImage,
            0x0068 => FrameOp::ClearColorImage,
            0x0069 => FrameOp::ClearDepthStencilImage,
            0x006A => FrameOp::UpdateBuffer,
            0x0070 => FrameOp::PipelineBarrier,
            0x0078 => FrameOp::SetEvent,
            0x0079 => FrameOp::ResetEvent,
            0x007A => FrameOp::WaitEvents,
            0x0090 => FrameOp::HostSplit,
            0x00A0 => FrameOp::BuildAccelerationStructures,
            0x00A1 => FrameOp::TraceRays,
            0x00A2 => FrameOp::CopyAccelerationStructure,
            0x00A3 => FrameOp::WriteAccelerationStructuresProperties,
            0x00A4 => FrameOp::TraceRaysIndirect,
            0x00A5 => FrameOp::TraceRaysIndirect2,
            0x00A6 => FrameOp::CopyAccelerationStructureToMemory,
            0x00B0 => FrameOp::ResetQueryPool,
            0x00B1 => FrameOp::WriteTimestamp,
            0x00B2 => FrameOp::BeginQuery,
            0x00B3 => FrameOp::EndQuery,
            0x00B4 => FrameOp::CopyQueryPoolResults,
            _ => return None,
        })
    }

    /// All `FrameOp` variants in the wire dictionary.
    pub const ALL: &'static [Self] = &[
        FrameOp::BeginRenderPass,
        FrameOp::EndRenderPass,
        FrameOp::BindDepthAttachment,
        FrameOp::BindColorAttachments,
        FrameOp::BindPipeline,
        FrameOp::BindDescriptors,
        FrameOp::BindVertexBuf,
        FrameOp::BindIndexBuf,
        FrameOp::BindDescriptorArray,
        FrameOp::SetViewport,
        FrameOp::SetScissor,
        FrameOp::PushConstants,
        FrameOp::SetCullMode,
        FrameOp::SetFrontFace,
        FrameOp::SetDepthTestEnable,
        FrameOp::SetDepthWriteEnable,
        FrameOp::SetDepthCompareOp,
        FrameOp::SetPrimitiveTopology,
        FrameOp::SetRasterizerDiscardEnable,
        FrameOp::SetDepthBoundsTestEnable,
        FrameOp::SetDepthBounds,
        FrameOp::SetStencilTestEnable,
        FrameOp::SetStencilOp,
        FrameOp::SetStencilCompareMask,
        FrameOp::SetStencilWriteMask,
        FrameOp::SetStencilReference,
        FrameOp::SetDepthBiasEnable,
        FrameOp::SetDepthBias,
        FrameOp::SetPrimitiveRestartEnable,
        FrameOp::SetBlendConstants,
        FrameOp::SetViewIndex,
        FrameOp::Draw,
        FrameOp::DrawIndexed,
        FrameOp::DrawIndirect,
        FrameOp::DrawIndexedIndirect,
        FrameOp::DrawIndirectCount,
        FrameOp::DrawIndexedIndirectCount,
        FrameOp::DrawMulti,
        FrameOp::DrawMultiIndexed,
        FrameOp::SetColorWriteEnable,
        FrameOp::SetVertexInput,
        FrameOp::SetExtDynState3,
        FrameOp::Dispatch,
        FrameOp::DispatchIndirect,
        FrameOp::DispatchBase,
        FrameOp::CopyBufToImg,
        FrameOp::CopyImgToBuf,
        FrameOp::Blit,
        FrameOp::FillBuffer,
        FrameOp::CopyBuffer,
        FrameOp::CopyImage,
        FrameOp::ClearAttachments,
        FrameOp::ResolveImage,
        FrameOp::ClearColorImage,
        FrameOp::ClearDepthStencilImage,
        FrameOp::UpdateBuffer,
        FrameOp::PipelineBarrier,
        FrameOp::SetEvent,
        FrameOp::ResetEvent,
        FrameOp::WaitEvents,
        FrameOp::HostSplit,
        FrameOp::BuildAccelerationStructures,
        FrameOp::TraceRays,
        FrameOp::CopyAccelerationStructure,
        FrameOp::WriteAccelerationStructuresProperties,
        FrameOp::TraceRaysIndirect,
        FrameOp::TraceRaysIndirect2,
        FrameOp::CopyAccelerationStructureToMemory,
        FrameOp::ResetQueryPool,
        FrameOp::WriteTimestamp,
        FrameOp::BeginQuery,
        FrameOp::EndQuery,
        FrameOp::CopyQueryPoolResults,
    ];

    /// Return the slice of all `FrameOp` variants.
    pub const fn all() -> &'static [Self] {
        Self::ALL
    }

    /// The u16 wire encoding of this op.
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Whether this op is valid inside a frame command stream.
    pub const fn valid_for_frame(self) -> bool {
        true
    }

    /// Whether this op is permitted while a render pass is active (Vulkan
    /// `Inside` or `Both` render pass scope).
    ///
    /// Note: `PipelineBarrier` and `WaitEvents` are permitted both inside and
    /// outside render passes (consistent with `vkCmdPipelineBarrier` and
    /// `vkCmdWaitEvents`), whereas `SetEvent` and `ResetEvent` are only valid
    /// outside render passes. `SetViewIndex` is for render pass / draw updates.
    pub const fn is_valid_in_render_pass(self) -> bool {
        match self {
            FrameOp::BeginRenderPass
            | FrameOp::Dispatch
            | FrameOp::DispatchIndirect
            | FrameOp::DispatchBase
            | FrameOp::CopyBufToImg
            | FrameOp::CopyImgToBuf
            | FrameOp::Blit
            | FrameOp::FillBuffer
            | FrameOp::CopyBuffer
            | FrameOp::CopyImage
            | FrameOp::ResolveImage
            | FrameOp::ClearColorImage
            | FrameOp::ClearDepthStencilImage
            | FrameOp::UpdateBuffer
            | FrameOp::SetEvent
            | FrameOp::ResetEvent
            | FrameOp::HostSplit
            | FrameOp::BuildAccelerationStructures
            | FrameOp::TraceRays
            | FrameOp::CopyAccelerationStructure
            | FrameOp::WriteAccelerationStructuresProperties
            | FrameOp::TraceRaysIndirect
            | FrameOp::TraceRaysIndirect2
            | FrameOp::CopyAccelerationStructureToMemory
            | FrameOp::ResetQueryPool
            | FrameOp::CopyQueryPoolResults => false,

            FrameOp::EndRenderPass
            | FrameOp::BindDepthAttachment
            | FrameOp::BindColorAttachments
            | FrameOp::BindPipeline
            | FrameOp::BindDescriptors
            | FrameOp::BindVertexBuf
            | FrameOp::BindIndexBuf
            | FrameOp::BindDescriptorArray
            | FrameOp::SetViewport
            | FrameOp::SetScissor
            | FrameOp::PushConstants
            | FrameOp::SetCullMode
            | FrameOp::SetFrontFace
            | FrameOp::SetDepthTestEnable
            | FrameOp::SetDepthWriteEnable
            | FrameOp::SetDepthCompareOp
            | FrameOp::SetPrimitiveTopology
            | FrameOp::SetRasterizerDiscardEnable
            | FrameOp::SetDepthBoundsTestEnable
            | FrameOp::SetDepthBounds
            | FrameOp::SetStencilTestEnable
            | FrameOp::SetStencilOp
            | FrameOp::SetStencilCompareMask
            | FrameOp::SetStencilWriteMask
            | FrameOp::SetStencilReference
            | FrameOp::SetDepthBiasEnable
            | FrameOp::SetDepthBias
            | FrameOp::SetPrimitiveRestartEnable
            | FrameOp::SetBlendConstants
            | FrameOp::SetViewIndex
            | FrameOp::Draw
            | FrameOp::DrawIndexed
            | FrameOp::DrawIndirect
            | FrameOp::DrawIndexedIndirect
            | FrameOp::DrawIndirectCount
            | FrameOp::DrawIndexedIndirectCount
            | FrameOp::DrawMulti
            | FrameOp::DrawMultiIndexed
            | FrameOp::SetColorWriteEnable
            | FrameOp::SetVertexInput
            | FrameOp::SetExtDynState3
            | FrameOp::ClearAttachments
            | FrameOp::PipelineBarrier
            | FrameOp::WaitEvents
            | FrameOp::WriteTimestamp
            | FrameOp::BeginQuery
            | FrameOp::EndQuery => true,
        }
    }
}

impl TryFrom<u16> for FrameOp {
    type Error = u16;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::from_u16(value).ok_or(value)
    }
}

impl From<FrameOp> for u16 {
    fn from(op: FrameOp) -> Self {
        op.as_u16()
    }
}

/// Sub-op tags carried as byte 0 of [`FrameOp::SetExtDynState3`] bodies.
pub mod ext_dyn3 {
    /// Dynamic polygon fill mode (`u32`: `VkPolygonMode`).
    pub const POLYGON_MODE: u8 = 1;
    /// Dynamic depth clamp enable (`u32`: `VkBool32`).
    pub const DEPTH_CLAMP_ENABLE: u8 = 2;
    /// Dynamic depth clip enable (`u32`: `VkBool32`).
    pub const DEPTH_CLIP_ENABLE: u8 = 3;
    /// Dynamic `[-1, 1]` depth range (`u32`: `VkBool32`).
    pub const DEPTH_CLIP_NEGATIVE_ONE_TO_ONE: u8 = 4;
    /// Dynamic provoking vertex mode (`u32`: `VkProvokingVertexModeEXT`).
    pub const PROVOKING_VERTEX_MODE: u8 = 5;
    /// Dynamic logic-op enable (`u32`: `VkBool32`).
    pub const LOGIC_OP_ENABLE: u8 = 6;
    /// Dynamic line rasterization mode (`u32`: `VkLineRasterizationModeEXT`).
    pub const LINE_RASTERIZATION_MODE: u8 = 7;
    /// Dynamic per-attachment color blend enable (`first: u32, count: u32, u8[count]`).
    pub const COLOR_BLEND_ENABLE: u8 = 8;
    /// Dynamic per-attachment blend equations (`first: u32, count: u32, [u32; 6][count]`).
    pub const COLOR_BLEND_EQUATION: u8 = 9;
    /// Dynamic per-attachment color write masks (`first: u32, count: u32, u8[count]`).
    pub const COLOR_WRITE_MASK: u8 = 10;
    /// Dynamic line stipple (`factor: u32, pattern: u16`).
    pub const LINE_STIPPLE: u8 = 11;
    /// Dynamic vertex binding strides (`first: u32, count: u32, u32[count]`).
    pub const VERTEX_BINDING_STRIDE: u8 = 12;
    /// Clear dynamic vertex binding stride overrides (`()`).
    pub const CLEAR_VERTEX_BINDING_STRIDES: u8 = 13;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_op_roundtrip() {
        let mut seen = std::collections::HashSet::new();
        for &op in FrameOp::all() {
            assert!(seen.insert(op.as_u16()), "duplicate FrameOp wire code {:#06x}", op.as_u16());
            assert_eq!(FrameOp::from_u16(op.as_u16()), Some(op));
            assert_eq!(FrameOp::try_from(u16::from(op)), Ok(op));
            assert!(op.valid_for_frame());
        }
        assert!(FrameOp::SetViewIndex.is_valid_in_render_pass());
        assert!(FrameOp::SetExtDynState3.is_valid_in_render_pass());
        assert!(!FrameOp::SetEvent.is_valid_in_render_pass());
        assert!(!FrameOp::ResetEvent.is_valid_in_render_pass());
        assert!(FrameOp::WaitEvents.is_valid_in_render_pass());
        assert_eq!(
            FrameOp::WaitEvents.is_valid_in_render_pass(),
            FrameOp::PipelineBarrier.is_valid_in_render_pass()
        );
    }

    #[test]
    fn frame_op_rejects_unknown() {
        assert_eq!(FrameOp::from_u16(0x0099), None);
        assert_eq!(FrameOp::from_u16(0xFFFF), None);
    }
}
