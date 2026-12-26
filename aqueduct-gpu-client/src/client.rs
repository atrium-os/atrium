//! `GpuClient` — guest-side wrapper around an [`aqueduct::Connection`]
//! for the `CLASS_GPU` opcode class.
//!
//! Owns the connection, performs the handshake, allocates resource
//! IDs, sends typed envelopes, and demultiplexes async events from
//! request-response replies via an internal event queue.

use std::collections::VecDeque;
use std::time::Duration;

use aqueduct::envelope::flag;
use aqueduct::{Connection, Message};

use aqueduct_gpu::ids::{IdNamespace, ResourceId};
use aqueduct_gpu::opcodes::*;
use aqueduct_gpu::payloads::*;
use aqueduct_gpu::CLASS_GPU;

use crate::error::{GpuClientError, GpuClientResult};
use crate::ids::IdAllocator;

/// The current aqueduct-gpu protocol version this client speaks.
/// Bumped in lockstep with `docs/spec/aqueduct-gpu.md`.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum payload bytes sent or requested in a single `OP_GPU_BUFFER_WRITE`
/// or `OP_GPU_BUFFER_READ` wire frame. Larger transfers are transparently split
/// into sequential chunks so buffers above `aqueduct::MAX_PAYLOAD` (16 MiB)
/// never hit the wire frame limit.
pub const MAX_INLINE_BUFFER_CHUNK: usize = 8 * 1024 * 1024;

/// Async event surfaced via [`GpuClient::recv_event`]. These are
/// server-initiated messages that arrive out of band of any specific
/// request-response cycle.
#[derive(Debug, Clone)]
pub enum GpuEvent {
    /// A previously-created fence has been signalled.
    FenceSignaled(FenceSignaledEvent),
    /// All resources on this connection are invalid; reconnect.
    DeviceLost(DeviceLostEvent),
    /// A fire-and-forget op failed validation.
    ValidationErr(ValidationErrEvent),
    /// Per-resource validation failure during bundle load.
    BundleLoadErr(BundleLoadErrEvent),
}

/// Guest-side aqueduct-gpu client.
///
/// Owns the underlying [`aqueduct::Connection`]; demultiplexes
/// async events into [`GpuClient::recv_event`] while letting
/// request-response calls (`handshake`, `allocate_memory`, etc.)
/// block transparently for their matching reply.
pub struct GpuClient {
    conn: Connection,
    ids: IdAllocator,
    handshake: Option<HandshakeResponse>,
    /// Events that arrived while we were waiting for a specific
    /// reply. Surfaced FIFO via [`recv_event`](GpuClient::recv_event).
    pending_events: VecDeque<GpuEvent>,
}

impl GpuClient {
    /// Wrap an already-connected [`aqueduct::Connection`]. Caller
    /// is responsible for connecting; this lets the client integrate
    /// with Portcullis-mediated socket handoff (fd-passed-in
    /// connection from the cap-mediator).
    ///
    /// You must call [`handshake`](Self::handshake) before any other
    /// method — most ops depend on handshake-negotiated capabilities
    /// and the `max_frame_bytes` cap for frame builders.
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            ids: IdAllocator::default(),
            handshake: None,
            pending_events: VecDeque::new(),
        }
    }

    /// Underlying connection (for advanced uses like kqueue
    /// registration via `AsRawFd`, or sharing the connection with
    /// other opcode classes).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Cached handshake response. `None` until
    /// [`handshake`](Self::handshake) succeeds.
    pub fn handshake_response(&self) -> Option<&HandshakeResponse> {
        self.handshake.as_ref()
    }

    /// Construct a [`FrameBuilder`](aqueduct_gpu::FrameBuilder) sized
    /// to the negotiated `max_frame_bytes`. Panics if called before
    /// handshake — the cap is unknown otherwise.
    pub fn frame_builder(&self) -> aqueduct_gpu::FrameBuilder {
        let cap = self
            .handshake
            .as_ref()
            .expect("call handshake() before frame_builder()")
            .max_frame_bytes;
        aqueduct_gpu::FrameBuilder::new(cap)
    }

    // ─── Handshake ─────────────────────────────────────────────────

    /// Perform the initial `OP_GPU_HANDSHAKE` exchange. Caches the
    /// response; subsequent ops use the negotiated caps.
    pub fn handshake(&mut self, kind: ClientKind) -> GpuClientResult<&HandshakeResponse> {
        let req = HandshakePayload {
            protocol_version: PROTOCOL_VERSION,
            client_kind: kind,
        };
        self.send(OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &req)?;
        let resp: HandshakeResponse = self.recv_response(OP_GPU_HANDSHAKE)?;
        validate_handshake_response(&resp)?;

        self.handshake = Some(resp);
        Ok(self.handshake.as_ref().unwrap())
    }

    // ─── Memory ────────────────────────────────────────────────────

    /// Allocate a shared-memory region on the host. Returns the
    /// host's response carrying the import token the guest kmod
    /// uses to expose the region to userspace.
    pub fn allocate_memory(
        &mut self,
        size: u64,
        usage: MemoryUsage,
    ) -> GpuClientResult<MemoryCreateResponse> {
        let region_id = self.alloc_id()?;
        let req = MemoryCreatePayload { region_id, size, usage };
        self.send(OP_GPU_MEMORY_CREATE, flag::RESPONSE_EXPECTED, &req)?;
        if self.checked_compute() {
            self.recv_checked_response(OP_GPU_MEMORY_CREATE)
        } else {
            self.recv_response(OP_GPU_MEMORY_CREATE)
        }
    }

    /// A CPU map fd of a host-visible region (`OP_GPU_MEMORY_MAP_FD`) and the
    /// bytes it maps. `Ok(None)`: the host has no direct mapping for it (the
    /// caller keeps the copy path); a transport error is an `Err`.
    pub fn memory_map_fd(
        &mut self,
        region_id: ResourceId,
    ) -> GpuClientResult<Option<(std::os::fd::OwnedFd, u64)>> {
        // Fds that came with earlier messages are not this answer's.
        while self.conn.take_fds(1).is_some() {}
        let req = MemoryMapFdPayload { region_id };
        self.send(OP_GPU_MEMORY_MAP_FD, flag::RESPONSE_EXPECTED, &req)?;
        let resp: Result<MemoryMapFdResponse, String> = self.recv_response(OP_GPU_MEMORY_MAP_FD)?;
        let fds = self.conn.take_fds(1);
        while self.conn.take_fds(1).is_some() {}
        match (resp, fds) {
            (Ok(r), Some(mut fds)) if r.region_id == region_id && fds.len() == 1 => {
                Ok(fds.pop().map(|fd| (fd, r.size)))
            }
            _ => Ok(None),
        }
    }

    /// Destroy a memory region. Fire-and-forget; failures surface
    /// via [`recv_event`](Self::recv_event) as `ValidationErr`.
    pub fn destroy_memory(&mut self, region_id: ResourceId) -> GpuClientResult<()> {
        let req = MemoryDestroyPayload { region_id };
        self.send(OP_GPU_MEMORY_DESTROY, 0, &req)
    }

    // ─── Images / buffers / samplers (all fire-and-forget) ────────

    /// Create an image. ID is pre-assigned. Returns it.
    pub fn create_image(&mut self, mut params: ImageCreatePayload) -> GpuClientResult<ResourceId> {
        params.image_id = self.alloc_id()?;
        if self.checked_graphics() {
            self.send_mutation(OP_GPU_IMAGE_CREATE, &params)?;
        } else {
            self.send(OP_GPU_IMAGE_CREATE, 0, &params)?;
        }
        Ok(params.image_id)
    }

    /// Destroy an image.
    pub fn destroy_image(&mut self, image_id: ResourceId) -> GpuClientResult<()> {
        let req = ImageDestroyPayload { image_id };
        self.send(OP_GPU_IMAGE_DESTROY, 0, &req)
    }

    /// Create an image view over an existing image (`OP_GPU_IMAGE_VIEW_CREATE`).
    /// ID is pre-assigned and returned on success.
    pub fn create_image_view(
        &mut self,
        mut params: ImageViewCreatePayload,
    ) -> GpuClientResult<ResourceId> {
        params.view_id = self.alloc_id()?;
        if self.full_graphics() {
            self.send_mutation(OP_GPU_IMAGE_VIEW_CREATE, &params)?;
        } else {
            self.send(OP_GPU_IMAGE_VIEW_CREATE, 0, &params)?;
        }
        Ok(params.view_id)
    }

    /// Destroy an image view (`OP_GPU_IMAGE_VIEW_DESTROY`).
    pub fn destroy_image_view(&mut self, view_id: ResourceId) -> GpuClientResult<()> {
        let req = ImageViewDestroyPayload { view_id };
        self.send(OP_GPU_IMAGE_VIEW_DESTROY, 0, &req)
    }

    /// Inline upload of pixel data to an image. Fire-and-forget; the
    /// host validates `pixels.len() == row_pitch * height` and surfaces
    /// failures via [`recv_event`](Self::recv_event) as `ValidationErr`.
    ///
    /// This is the tier-1 / debug-path upload route — small textures
    /// and glyph-atlas regions. Large textures should flow through
    /// buffer-staged copies (Phase 1.5+).
    pub fn write_image(
        &mut self,
        image_id: ResourceId,
        row_pitch: u32,
        pixels: Vec<u8>,
    ) -> GpuClientResult<()> {
        let req = ImageWritePayload { image_id, row_pitch, pixels };
        self.send(OP_GPU_IMAGE_WRITE, 0, &req)
    }

    /// Inline sub-region pixel write. Fire-and-forget; failures
    /// surface as `ValidationErr` events. The image must already
    /// exist (prior `create_image` + initial `write_image`). The
    /// pixels outside the declared `[dst_x..dst_x+width,
    /// dst_y..dst_y+height]` rect are untouched.
    ///
    /// Used by atrium-text's server-side glyph rasteriser to ship
    /// only newly-cached glyphs each frame instead of re-uploading
    /// the whole atlas.
    pub fn write_image_region(
        &mut self,
        image_id: ResourceId,
        dst_x: u32, dst_y: u32,
        width: u32, height: u32,
        row_pitch: u32,
        pixels: Vec<u8>,
    ) -> GpuClientResult<()> {
        let req = ImageWriteRegionPayload {
            image_id, dst_x, dst_y, width, height, row_pitch, pixels,
        };
        self.send(OP_GPU_IMAGE_WRITE_REGION, 0, &req)
    }

    /// Create a buffer. ID is pre-assigned. Returns it.
    pub fn create_buffer(&mut self, mut params: BufferCreatePayload) -> GpuClientResult<ResourceId> {
        params.buffer_id = self.alloc_id()?;
        self.send_mutation(OP_GPU_BUFFER_CREATE, &params)?;
        Ok(params.buffer_id)
    }

    /// Destroy a buffer.
    pub fn destroy_buffer(&mut self, buffer_id: ResourceId) -> GpuClientResult<()> {
        let req = BufferDestroyPayload { buffer_id };
        self.send(OP_GPU_BUFFER_DESTROY, 0, &req)
    }

    /// Inline buffer-content write. The ICD calls this on
    /// vkUnmapMemory (per buffer bound to the unmapped region)
    /// to sync host writes through to the daemon-side buffer
    /// storage.
    pub fn write_buffer(
        &mut self,
        buffer_id: ResourceId,
        offset: u64,
        bytes: Vec<u8>,
    ) -> GpuClientResult<()> {
        validate_buffer_range(OP_GPU_BUFFER_WRITE, buffer_id, offset, bytes.len() as u64)?;
        if bytes.len() <= MAX_INLINE_BUFFER_CHUNK {
            let req = aqueduct_gpu::payloads::BufferWritePayload {
                buffer_id,
                offset,
                bytes,
            };
            return self.send_mutation(aqueduct_gpu::opcodes::OP_GPU_BUFFER_WRITE, &req);
        }
        let end = offset + bytes.len() as u64;
        let mut cur_off = offset;
        for chunk in bytes.chunks(MAX_INLINE_BUFFER_CHUNK) {
            let req = aqueduct_gpu::payloads::BufferWritePayload {
                buffer_id,
                offset: cur_off,
                bytes: chunk.to_vec(),
            };
            self.send_mutation(aqueduct_gpu::opcodes::OP_GPU_BUFFER_WRITE, &req)?;
            cur_off += chunk.len() as u64;
        }
        debug_assert_eq!(cur_off, end);
        Ok(())
    }

    /// Inline buffer-content read.  Symmetric to [`write_buffer`].
    /// The ICD calls this from `vkInvalidateMappedMemoryRanges`
    /// (per buffer bound to the invalidated region) to pull
    /// daemon-side compute output back into the client's
    /// mapped pointer.  Request/response: blocks until the
    /// daemon's `BufferReadResponse` arrives.  A non-`None`
    /// diagnostic surfaces as `Validation` for symmetry with
    /// the other request/response ops.
    ///
    /// [`write_buffer`]: Self::write_buffer
    pub fn read_buffer(
        &mut self,
        buffer_id: ResourceId,
        offset: u64,
        size: u64,
    ) -> GpuClientResult<Vec<u8>> {
        let total_usize = validate_buffer_range(OP_GPU_BUFFER_READ, buffer_id, offset, size)?;
        if size <= MAX_INLINE_BUFFER_CHUNK as u64 {
            let req = aqueduct_gpu::payloads::BufferReadPayload {
                buffer_id,
                offset,
                size,
            };
            self.send(
                aqueduct_gpu::opcodes::OP_GPU_BUFFER_READ,
                flag::RESPONSE_EXPECTED,
                &req,
            )?;
            let resp: aqueduct_gpu::payloads::BufferReadResponse =
                self.recv_response(aqueduct_gpu::opcodes::OP_GPU_BUFFER_READ)?;
            validate_buffer_read_response(buffer_id, offset, total_usize, &resp)?;
            return Ok(resp.bytes);
        }

        let mut out = Vec::new();
        let mut remaining = size;
        let mut cur_off = offset;
        while remaining > 0 {
            let chunk_len = remaining.min(MAX_INLINE_BUFFER_CHUNK as u64);
            let req = aqueduct_gpu::payloads::BufferReadPayload {
                buffer_id,
                offset: cur_off,
                size: chunk_len,
            };
            self.send(
                aqueduct_gpu::opcodes::OP_GPU_BUFFER_READ,
                flag::RESPONSE_EXPECTED,
                &req,
            )?;
            let resp: aqueduct_gpu::payloads::BufferReadResponse =
                self.recv_response(aqueduct_gpu::opcodes::OP_GPU_BUFFER_READ)?;
            validate_buffer_read_response(buffer_id, cur_off, chunk_len as usize, &resp)?;
            out.extend_from_slice(&resp.bytes);
            cur_off += chunk_len;
            remaining -= chunk_len;
        }
        Ok(out)
    }

    /// Create a sampler. ID is pre-assigned. Returns it.
    pub fn create_sampler(&mut self, mut params: SamplerCreatePayload) -> GpuClientResult<ResourceId> {
        params.sampler_id = self.alloc_id()?;
        if self.full_graphics() {
            self.send_mutation(OP_GPU_SAMPLER_CREATE, &params)?;
        } else {
            self.send(OP_GPU_SAMPLER_CREATE, 0, &params)?;
        }
        Ok(params.sampler_id)
    }

    /// Destroy a sampler.
    pub fn destroy_sampler(&mut self, sampler_id: ResourceId) -> GpuClientResult<()> {
        let req = SamplerDestroyPayload { sampler_id };
        self.send(OP_GPU_SAMPLER_DESTROY, 0, &req)
    }

    /// Create a fence. ID is pre-assigned. Returns it.
    pub fn create_fence(&mut self) -> GpuClientResult<ResourceId> {
        let fence_id = self.alloc_id()?;
        let req = FenceCreatePayload { fence_id };
        self.send_mutation(OP_GPU_FENCE_CREATE, &req)?;
        Ok(fence_id)
    }

    /// Destroy a fence.
    pub fn destroy_fence(&mut self, fence_id: ResourceId) -> GpuClientResult<()> {
        let req = FenceDestroyPayload { fence_id };
        self.send(OP_GPU_FENCE_DESTROY, 0, &req)
    }

    // ─── Shaders ───────────────────────────────────────────────────

    /// Resolve a shader by content hash + target backend. Returns
    /// the resolved `shader_id` on cache hit; returns
    /// [`GpuClientError::ShaderResolveMissed`] on miss so the caller
    /// can decide whether to follow up with [`upload_shader`].
    ///
    /// [`upload_shader`]: Self::upload_shader
    pub fn resolve_shader(
        &mut self,
        bytecode_hash: [u8; 32],
        kind: ShaderKind,
        backend: aqueduct_gpu::BackendId,
    ) -> GpuClientResult<ResourceId> {
        let req = ShaderResolvePayload { bytecode_hash, kind, backend };
        self.send(OP_GPU_SHADER_RESOLVE, flag::RESPONSE_EXPECTED, &req)?;
        let resp: ShaderResolveResponse = self.recv_response(OP_GPU_SHADER_RESOLVE)?;

        match resp.status {
            ShaderResolveStatus::Hit => resp
                .shader_id
                .ok_or_else(|| GpuClientError::Validation {
                    opcode: OP_GPU_SHADER_RESOLVE,
                    resource_id: None,
                    diagnostic: "host returned Hit but no shader_id".into(),
                }),
            ShaderResolveStatus::Miss => Err(GpuClientError::shader_miss(bytecode_hash, resp.status)),
        }
    }

    /// Upload bytecode for a previously-missed shader. Cold path —
    /// in steady state shipped apps should always hit the resolve
    /// cache (warmed by atrium-pkg's install hook).
    pub fn upload_shader(
        &mut self,
        bytecode_hash: [u8; 32],
        kind: ShaderKind,
        backend: aqueduct_gpu::BackendId,
        bytecode: Vec<u8>,
    ) -> GpuClientResult<ResourceId> {
        let req = ShaderUploadPayload { bytecode_hash, kind, backend, bytecode };
        self.send(OP_GPU_SHADER_UPLOAD, flag::RESPONSE_EXPECTED, &req)?;
        let resp: ShaderUploadResponse = self.recv_response(OP_GPU_SHADER_UPLOAD)?;
        resp.shader_id.ok_or(GpuClientError::ShaderUploadRejected {
            diagnostic: resp.diagnostic,
        })
    }

    // ─── Pipelines ─────────────────────────────────────────────────

    /// Create a pipeline. ID is pre-assigned. Returns it.
    pub fn create_pipeline(
        &mut self,
        kind: PipelineKind,
        shaders: Vec<ResourceId>,
        state_blob: Vec<u8>,
    ) -> GpuClientResult<ResourceId> {
        let pipeline_id = self.alloc_id()?;
        let req = PipelineCreatePayload { pipeline_id, kind, shaders, state_blob };
        self.send_mutation(OP_GPU_PIPELINE_CREATE, &req)?;
        Ok(pipeline_id)
    }

    /// Variant of [`Client::create_pipeline`] that takes a caller-
    /// supplied pre-allocated ResourceId rather than allocating
    /// one itself. The ICD uses this because pipeline IDs double
    /// as VkPipeline handles -- the ID is allocated up-front by
    /// the device's own pool, and the daemon-side registration
    /// just needs to be told about it.
    pub fn create_pipeline_with_id(
        &mut self,
        pipeline_id: ResourceId,
        kind: PipelineKind,
        shaders: Vec<ResourceId>,
        state_blob: Vec<u8>,
    ) -> GpuClientResult<()> {
        let req = PipelineCreatePayload { pipeline_id, kind, shaders, state_blob };
        self.send_mutation(OP_GPU_PIPELINE_CREATE, &req)
    }

    /// Destroy a pipeline.
    pub fn destroy_pipeline(&mut self, pipeline_id: ResourceId) -> GpuClientResult<()> {
        let req = PipelineDestroyPayload { pipeline_id };
        self.send(OP_GPU_PIPELINE_DESTROY, 0, &req)
    }

    // ─── Buffer device address & ray tracing ───────────────────────

    /// Query the GPU virtual address of a buffer (`OP_GPU_BUFFER_DEVICE_ADDRESS`).
    pub fn get_buffer_device_address(&mut self, buffer_id: ResourceId) -> GpuClientResult<u64> {
        let req = BufferDeviceAddressPayload { buffer_id };
        self.send(OP_GPU_BUFFER_DEVICE_ADDRESS, flag::RESPONSE_EXPECTED, &req)?;
        let resp: BufferDeviceAddressResponse = self.recv_response(OP_GPU_BUFFER_DEVICE_ADDRESS)?;
        Ok(resp.address)
    }

    /// Query acceleration structure storage and scratch sizes (`OP_GPU_AS_BUILD_SIZES`).
    pub fn get_as_build_sizes(
        &mut self,
        req: AsBuildSizesPayload,
    ) -> GpuClientResult<AsBuildSizesResponse> {
        self.send(OP_GPU_AS_BUILD_SIZES, flag::RESPONSE_EXPECTED, &req)?;
        self.recv_response(OP_GPU_AS_BUILD_SIZES)
    }

    /// Create an acceleration structure (`OP_GPU_AS_CREATE`), allocating a fresh ID.
    pub fn create_acceleration_structure(
        &mut self,
        mut params: AsCreatePayload,
    ) -> GpuClientResult<AsCreateResponse> {
        params.as_id = self.alloc_id()?;
        self.create_acceleration_structure_with_id(params)
    }

    /// Create an acceleration structure (`OP_GPU_AS_CREATE`) using a caller-supplied ID.
    pub fn create_acceleration_structure_with_id(
        &mut self,
        params: AsCreatePayload,
    ) -> GpuClientResult<AsCreateResponse> {
        self.send(OP_GPU_AS_CREATE, flag::RESPONSE_EXPECTED, &params)?;
        self.recv_response(OP_GPU_AS_CREATE)
    }

    /// Destroy an acceleration structure (`OP_GPU_AS_DESTROY`).
    pub fn destroy_acceleration_structure(&mut self, as_id: ResourceId) -> GpuClientResult<()> {
        let req = AsDestroyPayload { as_id };
        self.send(OP_GPU_AS_DESTROY, 0, &req)
    }

    /// Create a ray-tracing pipeline (`OP_GPU_RT_PIPELINE_CREATE`), allocating a fresh ID.
    pub fn create_rt_pipeline(
        &mut self,
        mut params: RtPipelineCreatePayload,
    ) -> GpuClientResult<ResourceId> {
        params.pipeline_id = self.alloc_id()?;
        let id = params.pipeline_id;
        self.create_rt_pipeline_with_id(params)?;
        Ok(id)
    }

    /// Create a ray-tracing pipeline (`OP_GPU_RT_PIPELINE_CREATE`) using a caller-supplied ID.
    pub fn create_rt_pipeline_with_id(
        &mut self,
        params: RtPipelineCreatePayload,
    ) -> GpuClientResult<()> {
        let pid = params.pipeline_id;
        self.send(OP_GPU_RT_PIPELINE_CREATE, flag::RESPONSE_EXPECTED, &params)?;
        let resp: RtPipelineCreateResponse = self.recv_response(OP_GPU_RT_PIPELINE_CREATE)?;
        if !resp.ok {
            return Err(GpuClientError::Validation {
                opcode: OP_GPU_RT_PIPELINE_CREATE,
                resource_id: Some(pid),
                diagnostic: resp
                    .diagnostic
                    .unwrap_or_else(|| "ray-tracing pipeline creation failed".into()),
            });
        }
        Ok(())
    }

    /// Query packed SBT shader group handles (`OP_GPU_RT_SHADER_GROUP_HANDLES`).
    pub fn get_rt_shader_group_handles(
        &mut self,
        pipeline_id: ResourceId,
        first_group: u32,
        group_count: u32,
    ) -> GpuClientResult<RtShaderGroupHandlesResponse> {
        let req = RtShaderGroupHandlesPayload {
            pipeline_id,
            first_group,
            group_count,
        };
        self.send(OP_GPU_RT_SHADER_GROUP_HANDLES, flag::RESPONSE_EXPECTED, &req)?;
        let resp: RtShaderGroupHandlesResponse =
            self.recv_response(OP_GPU_RT_SHADER_GROUP_HANDLES)?;
        validate_rt_shader_group_handles_response(pipeline_id, group_count, &resp)?;
        Ok(resp)
    }

    // ─── Query pools ───────────────────────────────────────────────

    /// Create a GPU query pool (`OP_GPU_QUERY_POOL_CREATE`), allocating a fresh ID.
    /// Rejects `query_count == 0` or `query_count > MAX_QUERY_POOL_COUNT`.
    pub fn create_query_pool(
        &mut self,
        query_type: QueryType,
        query_count: u32,
    ) -> GpuClientResult<ResourceId> {
        validate_query_pool_create_count(None, query_count)?;
        let pool_id = self.alloc_id()?;
        self.create_query_pool_with_id(pool_id, query_type, query_count)?;
        Ok(pool_id)
    }

    /// Create a GPU query pool (`OP_GPU_QUERY_POOL_CREATE`) using a caller-supplied ID.
    /// Rejects `query_count == 0` or `query_count > MAX_QUERY_POOL_COUNT`.
    pub fn create_query_pool_with_id(
        &mut self,
        pool_id: ResourceId,
        query_type: QueryType,
        query_count: u32,
    ) -> GpuClientResult<()> {
        validate_query_pool_create_count(Some(pool_id), query_count)?;
        let req = QueryPoolCreatePayload {
            pool_id,
            query_type,
            query_count,
        };
        if self.gpu_queries() {
            self.send_mutation(OP_GPU_QUERY_POOL_CREATE, &req)
        } else {
            self.send(OP_GPU_QUERY_POOL_CREATE, 0, &req)
        }
    }

    /// Destroy a GPU query pool (`OP_GPU_QUERY_POOL_DESTROY`).
    pub fn destroy_query_pool(&mut self, pool_id: ResourceId) -> GpuClientResult<()> {
        let req = QueryPoolDestroyPayload { pool_id };
        self.send(OP_GPU_QUERY_POOL_DESTROY, 0, &req)
    }

    /// Reset a range of queries in a query pool from the host (`OP_GPU_QUERY_POOL_RESET`).
    /// Rejects `query_count > MAX_QUERY_POOL_COUNT` and `first_query + query_count` overflow.
    pub fn reset_query_pool(
        &mut self,
        pool_id: ResourceId,
        first_query: u32,
        query_count: u32,
    ) -> GpuClientResult<()> {
        validate_query_pool_range(OP_GPU_QUERY_POOL_RESET, pool_id, first_query, query_count)?;
        let req = QueryPoolResetPayload {
            pool_id,
            first_query,
            query_count,
        };
        if self.gpu_queries() {
            self.send_mutation(OP_GPU_QUERY_POOL_RESET, &req)
        } else {
            self.send(OP_GPU_QUERY_POOL_RESET, 0, &req)
        }
    }

    /// Read back query pool results (`OP_GPU_QUERY_POOL_RESULTS`).
    /// Rejects `query_count > MAX_QUERY_POOL_COUNT`, range overflow, and oversized host responses.
    pub fn get_query_pool_results(
        &mut self,
        pool_id: ResourceId,
        first_query: u32,
        query_count: u32,
        flags: u32,
    ) -> GpuClientResult<QueryPoolResultsResponse> {
        validate_query_pool_range(OP_GPU_QUERY_POOL_RESULTS, pool_id, first_query, query_count)?;
        let req = QueryPoolResultsPayload {
            pool_id,
            first_query,
            query_count,
            flags,
        };
        self.send(OP_GPU_QUERY_POOL_RESULTS, flag::RESPONSE_EXPECTED, &req)?;
        let resp: QueryPoolResultsResponse = self.recv_response(OP_GPU_QUERY_POOL_RESULTS)?;
        validate_query_pool_results_response(pool_id, query_count, &resp)?;
        Ok(resp)
    }

    // ─── Frame submit + fence wait ────────────────────────────────

    /// Submit a complete frame command stream. Consumes the
    /// [`FrameBuilder`](aqueduct_gpu::FrameBuilder); the caller can
    /// build a fresh one (via [`frame_builder`](Self::frame_builder))
    /// for the next frame.
    ///
    /// Fire-and-forget; completion is signalled via the fence.
    pub fn submit_frame(
        &mut self,
        fence_id: ResourceId,
        builder: aqueduct_gpu::FrameBuilder,
        timeline: u64,
    ) -> GpuClientResult<()> {
        let req = SubmitFramePayload {
            fence_id,
            timeline,
            command_buf: builder.into_buf(),
        };
        self.send_mutation(OP_GPU_SUBMIT_FRAME, &req)
    }

    /// Zero-copy variant of [`submit_frame`](Self::submit_frame) sending an
    /// already-encoded frame command byte slice without cloning `FrameBuilder`.
    pub fn submit_frame_bytes(
        &mut self,
        fence_id: ResourceId,
        command_buf: &[u8],
        timeline: u64,
    ) -> GpuClientResult<()> {
        #[derive(serde::Serialize)]
        struct SubmitFrameRef<'a> {
            fence_id: ResourceId,
            timeline: u64,
            command_buf: &'a [u8],
        }
        let req = SubmitFrameRef {
            fence_id,
            timeline,
            command_buf,
        };
        self.send_mutation(OP_GPU_SUBMIT_FRAME, &req)
    }

    /// Wait for a fence to signal. Returns `Ok(true)` if signalled,
    /// `Ok(false)` if the timeout expired. `timeout_ns == u64::MAX`
    /// blocks indefinitely.
    pub fn wait_fence(&mut self, fence_id: ResourceId, timeout_ns: u64) -> GpuClientResult<bool> {
        let req = WaitFencePayload { fence_id, timeout_ns };
        self.send(OP_GPU_WAIT_FENCE, flag::RESPONSE_EXPECTED, &req)?;
        let resp: WaitFenceResponse = self.recv_response(OP_GPU_WAIT_FENCE)?;
        // An unchecked session reports a refused pipeline only as an async
        // event; the work this fence covers ran without it, so the wait fails.
        if let Some(i) = self.pending_events.iter().position(|e| {
            matches!(e, GpuEvent::ValidationErr(v) if v.opcode == OP_GPU_PIPELINE_CREATE)
        }) {
            if let Some(GpuEvent::ValidationErr(v)) = self.pending_events.remove(i) {
                return Err(GpuClientError::Validation {
                    opcode: v.opcode,
                    resource_id: v.resource_id,
                    diagnostic: v.diagnostic,
                });
            }
        }
        Ok(resp.signalled)
    }

    // ─── Surface share ─────────────────────────────────────────────

    /// Hand frescod a reference to an image. Returns the share
    /// token the caller passes via fresco-protocol's
    /// `slot_set_texture`.
    pub fn share_surface(
        &mut self,
        image_id: ResourceId,
        purpose: impl Into<String>,
    ) -> GpuClientResult<[u8; 32]> {
        let req = ShareSurfacePayload { image_id, purpose: purpose.into() };
        self.send(OP_GPU_SHARE_SURFACE, flag::RESPONSE_EXPECTED, &req)?;
        let resp: ShareSurfaceResponse = self.recv_response(OP_GPU_SHARE_SURFACE)?;
        Ok(resp.share_token)
    }

    /// Present a rendered swapchain image to a Fresco surface.
    /// Fire-and-forget; the host endpoint routes the image's
    /// pixels through to its per-window WindowSurface.
    pub fn present(
        &mut self,
        image_id:   ResourceId,
        surface_id: u64,
        frame_id:   u64,
    ) -> GpuClientResult<()> {
        let req = PresentPayload { image_id, surface_id, frame_id };
        self.send(OP_GPU_PRESENT, 0, &req)
    }

    // ─── Bundle lifecycle ──────────────────────────────────────────

    /// Load a third-party scene-graph bundle. Returns the
    /// `bundle_namespace` tag the host assigned for the bundle's
    /// resources, or [`GpuClientError::BundleLoadFailed`] if any
    /// declared resource failed validation.
    pub fn bundle_load(
        &mut self,
        manifest_cas_hash: [u8; 32],
        display_name: impl Into<String>,
    ) -> GpuClientResult<u8> {
        let req = BundleLoadPayload {
            manifest_cas_hash,
            display_name: display_name.into(),
        };
        self.send(OP_GPU_BUNDLE_LOAD, flag::RESPONSE_EXPECTED, &req)?;

        // Bundle load can interleave per-resource error events with
        // the eventual response; collect both until response arrives.
        let mut load_errs: Vec<String> = Vec::new();
        let resp: BundleLoadResponse = loop {
            let m = self.recv_class_message()?;
            match m.op {
                OP_GPU_BUNDLE_LOAD_ERR => {
                    let ev: BundleLoadErrEvent = postcard::from_bytes(&m.payload)?;
                    load_errs.push(format!(
                        "bundle local-id {:#x}: {}",
                        ev.bundle_local_id, ev.diagnostic
                    ));
                }
                OP_GPU_BUNDLE_LOAD if m.flags & flag::IS_RESPONSE != 0 => {
                    break postcard::from_bytes(&m.payload)?;
                }
                _ => self.maybe_queue_event(m)?,
            }
        };

        match resp.bundle_namespace {
            Some(ns) => Ok(ns),
            None => Err(GpuClientError::BundleLoadFailed {
                manifest_cas_hash,
                messages: load_errs,
            }),
        }
    }

    /// Unload a previously-loaded bundle.
    pub fn bundle_unload(&mut self, bundle_namespace: u8) -> GpuClientResult<()> {
        let req = BundleUnloadPayload { bundle_namespace };
        self.send(OP_GPU_BUNDLE_UNLOAD, 0, &req)
    }

    // ─── Event reception ───────────────────────────────────────────

    /// Pull the next async event. With `timeout = None`, blocks
    /// indefinitely; with `Some(Duration)`, waits at most that long.
    /// Returns `Ok(None)` only when a timeout expires.
    ///
    /// Events that arrived during prior request-response calls are
    /// surfaced from an internal queue before reading from the wire.
    pub fn recv_event(&mut self, timeout: Option<Duration>) -> GpuClientResult<Option<GpuEvent>> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }
        let m = match timeout {
            None => self.recv_class_message()?,
            Some(t) => match self.conn.recv_message_or_timeout(t)? {
                None => return Ok(None),
                Some(m) if m.opcode_class == CLASS_GPU => m,
                Some(m) => return Err(GpuClientError::UnexpectedClass(m.opcode_class)),
            },
        };
        Self::message_to_event(m).map(Some)
    }

    // ─── Internals ─────────────────────────────────────────────────

    fn alloc_id(&mut self) -> GpuClientResult<ResourceId> {
        self.ids.next().ok_or(GpuClientError::IdNamespaceExhausted)
    }

    /// A checked compute worker acknowledges completion or rejection on the same
    /// opcode. Other backends retain the original one-way messages.
    fn send_mutation<T: serde::Serialize>(&mut self, op: u16, payload: &T) -> GpuClientResult<()> {
        if !self.checked_compute() {
            return self.send(op, 0, payload);
        }
        self.send(op, flag::RESPONSE_EXPECTED, payload)?;
        self.recv_checked_response(op)
    }

    fn recv_checked_response<T: serde::de::DeserializeOwned>(&mut self, op: u16) -> GpuClientResult<T> {
        let result: Result<T, String> = self.recv_response(op)?;
        result.map_err(|diagnostic| GpuClientError::Validation {
            opcode: op, resource_id: None, diagnostic,
        })
    }

    /// This connection executes checked compute work synchronously.
    pub fn checked_compute(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0)
    }

    /// The executor accepts the checked offscreen graphics profile.
    pub fn checked_graphics(&self) -> bool {
        self.checked_compute() && self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_CHECKED_GRAPHICS != 0)
    }

    /// Host supports full Vulkan 1.3 graphics (`CAPS_FULL_GRAPHICS`).
    pub fn full_graphics(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0)
    }

    /// Host supports `VK_KHR_buffer_device_address`.
    pub fn buffer_device_address(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS != 0)
    }

    /// Host supports `VK_KHR_ray_query` + acceleration structures.
    pub fn ray_query(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_RAY_QUERY != 0)
    }

    /// Host supports `VK_KHR_ray_tracing_pipeline`.
    pub fn ray_tracing_pipeline(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_RAY_TRACING_PIPELINE != 0)
    }

    /// Host supports descriptor indexing (`CAPS_DESCRIPTOR_INDEXING`).
    pub fn descriptor_indexing(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_DESCRIPTOR_INDEXING != 0)
    }

    /// Host supports GPU occlusion and timestamp queries (`CAPS_GPU_QUERIES`).
    pub fn gpu_queries(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_GPU_QUERIES != 0)
    }

    /// Host supports indirect draw count commands (`CAPS_DRAW_INDIRECT_COUNT`).
    pub fn draw_indirect_count(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT != 0)
    }

    /// Host supports 4x MSAA images and `FrameOp::ResolveImage` (`CAPS_MSAA_4X`).
    pub fn msaa_4x(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_MSAA_4X != 0)
    }

    /// Host supports timeline semaphores (`CAPS_TIMELINE_SEMAPHORE`).
    pub fn timeline_semaphore(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_TIMELINE_SEMAPHORE != 0)
    }

    /// Host supports 64-bit integer and 16-bit float shader operations (`CAPS_SHADER_I64_F16`).
    pub fn shader_i64_f16(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_SHADER_I64_F16 != 0)
    }

    /// Host supports 8-bit/16-bit integer shaders and integer dot product (`CAPS_SHADER_I8_I16_DOT`).
    pub fn shader_i8_i16_dot(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_SHADER_I8_I16_DOT != 0)
    }

    /// Host supports extended Wave 8A frame commands and logic ops (`CAPS_EXTENDED_CMDS`).
    pub fn extended_cmds(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_EXTENDED_CMDS != 0)
    }

    /// Host supports BC1-BC7 block-compressed image formats (`CAPS_BC_FORMATS`).
    pub fn bc_formats(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_BC_FORMATS != 0)
    }

    /// Host supports multiview render passes and GPU events (`CAPS_MULTIVIEW_SUBPASS`).
    pub fn multiview_subpass(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_MULTIVIEW_SUBPASS != 0)
    }

    /// Host renders and samples 32-bit-per-channel colour targets
    /// (`CAPS_WIDE_COLOR_TARGETS`).
    pub fn wide_color_targets(&self) -> bool {
        self.handshake.as_ref().is_some_and(|h|
            h.caps & HandshakeResponse::CAPS_WIDE_COLOR_TARGETS != 0)
    }

    fn send<T: serde::Serialize>(&mut self, op: u16, flags: u16, payload: &T) -> GpuClientResult<()> {
        let bytes = postcard::to_stdvec(payload)?;
        self.conn.send_message(CLASS_GPU, op, flags, &bytes)?;
        Ok(())
    }

    /// Receive the next CLASS_GPU message. Queues any async events
    /// (FENCE_SIGNALED, DEVICE_LOST, VALIDATION_ERR, BUNDLE_LOAD_ERR)
    /// into `pending_events` rather than surfacing them to the
    /// request-response caller. CLASS_GPU is the only acceptable class;
    /// other classes yield `UnexpectedClass`.
    fn recv_class_message(&mut self) -> GpuClientResult<Message> {
        loop {
            let m = self.conn.recv_message()?;
            if m.opcode_class != CLASS_GPU {
                return Err(GpuClientError::UnexpectedClass(m.opcode_class));
            }
            if Self::is_async_event(m.op) {
                let ev = Self::message_to_event(m)?;
                self.pending_events.push_back(ev);
                continue;
            }
            return Ok(m);
        }
    }

    /// Receive the response for a specific opcode. Async events that
    /// interleave are queued; unexpected ops surface as
    /// `UnexpectedOp`.
    fn recv_response<R: serde::de::DeserializeOwned>(&mut self, expected: u16) -> GpuClientResult<R> {
        let m = self.recv_class_message()?;
        if m.op != expected || m.flags & flag::IS_RESPONSE == 0 {
            return Err(GpuClientError::UnexpectedOp { actual: m.op, expected });
        }
        Ok(postcard::from_bytes(&m.payload)?)
    }

    fn is_async_event(op: u16) -> bool {
        matches!(
            op,
            OP_GPU_FENCE_SIGNALED
                | OP_GPU_DEVICE_LOST
                | OP_GPU_VALIDATION_ERR
                | OP_GPU_BUNDLE_LOAD_ERR
        )
    }

    fn message_to_event(m: Message) -> GpuClientResult<GpuEvent> {
        Ok(match m.op {
            OP_GPU_FENCE_SIGNALED => GpuEvent::FenceSignaled(postcard::from_bytes(&m.payload)?),
            OP_GPU_DEVICE_LOST    => GpuEvent::DeviceLost(postcard::from_bytes(&m.payload)?),
            OP_GPU_VALIDATION_ERR => GpuEvent::ValidationErr(postcard::from_bytes(&m.payload)?),
            OP_GPU_BUNDLE_LOAD_ERR => GpuEvent::BundleLoadErr(postcard::from_bytes(&m.payload)?),
            _ => return Err(GpuClientError::UnexpectedOp { actual: m.op, expected: 0 }),
        })
    }

    fn maybe_queue_event(&mut self, m: Message) -> GpuClientResult<()> {
        if Self::is_async_event(m.op) {
            let ev = Self::message_to_event(m)?;
            self.pending_events.push_back(ev);
            Ok(())
        } else {
            Err(GpuClientError::UnexpectedOp { actual: m.op, expected: 0 })
        }
    }
}

// ─── Pure validation helpers (also verified via Kani/Miri) ─────

fn validate_handshake_response(resp: &HandshakeResponse) -> GpuClientResult<()> {
    if resp.protocol_version != PROTOCOL_VERSION {
        return Err(GpuClientError::ProtocolMismatch {
            client: PROTOCOL_VERSION,
            host: resp.protocol_version,
        });
    }
    Ok(())
}

#[cfg(kani)]
fn check_buffer_range(offset: u64, size: u64) -> Option<usize> {
    let total_usize = usize::try_from(size).ok()?;
    offset.checked_add(size)?;
    Some(total_usize)
}

fn validate_buffer_range(
    opcode: u16,
    buffer_id: ResourceId,
    offset: u64,
    size: u64,
) -> GpuClientResult<usize> {
    let total_usize = usize::try_from(size).map_err(|_| GpuClientError::Validation {
        opcode,
        resource_id: Some(buffer_id),
        diagnostic: format!("buffer range size {size} exceeds platform usize"),
    })?;
    offset.checked_add(size).ok_or_else(|| GpuClientError::Validation {
        opcode,
        resource_id: Some(buffer_id),
        diagnostic: "buffer range offset + size overflows u64".into(),
    })?;
    Ok(total_usize)
}

fn check_buffer_read_response_len(expected_len: usize, actual_len: usize) -> bool {
    actual_len == expected_len
}

fn validate_buffer_read_response(
    buffer_id: ResourceId,
    offset: u64,
    expected_len: usize,
    resp: &BufferReadResponse,
) -> GpuClientResult<()> {
    if let Some(ref diag) = resp.diagnostic {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_BUFFER_READ,
            resource_id: Some(buffer_id),
            diagnostic: diag.clone(),
        });
    }
    if !check_buffer_read_response_len(expected_len, resp.bytes.len()) {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_BUFFER_READ,
            resource_id: Some(buffer_id),
            diagnostic: format!(
                "read_buffer at offset {offset} returned {} bytes, expected {expected_len}",
                resp.bytes.len()
            ),
        });
    }
    Ok(())
}

fn check_rt_shader_group_handles_lens(
    group_count: u32,
    handle_size: u32,
    handles_len: usize,
) -> bool {
    if group_count > 0 && handle_size == 0 {
        return false;
    }
    let expected_len = usize::try_from(group_count).ok().and_then(|gc| {
        usize::try_from(handle_size)
            .ok()
            .and_then(|hs| gc.checked_mul(hs))
    });
    expected_len == Some(handles_len)
}

fn validate_rt_shader_group_handles_response(
    pipeline_id: ResourceId,
    group_count: u32,
    resp: &RtShaderGroupHandlesResponse,
) -> GpuClientResult<()> {
    if let Some(ref diag) = resp.diagnostic {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_RT_SHADER_GROUP_HANDLES,
            resource_id: Some(pipeline_id),
            diagnostic: diag.clone(),
        });
    }
    if !check_rt_shader_group_handles_lens(group_count, resp.handle_size, resp.handles.len()) {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_RT_SHADER_GROUP_HANDLES,
            resource_id: Some(pipeline_id),
            diagnostic: format!(
                "malformed RT shader group handles response: len={} != group_count({}) * handle_size({})",
                resp.handles.len(),
                group_count,
                resp.handle_size,
            ),
        });
    }
    Ok(())
}

fn check_query_pool_create_count(query_count: u32) -> bool {
    query_count > 0 && query_count <= MAX_QUERY_POOL_COUNT
}

fn validate_query_pool_create_count(
    resource_id: Option<ResourceId>,
    query_count: u32,
) -> GpuClientResult<()> {
    if !check_query_pool_create_count(query_count) {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_QUERY_POOL_CREATE,
            resource_id,
            diagnostic: format!(
                "query_count {query_count} out of range 1..={MAX_QUERY_POOL_COUNT}"
            ),
        });
    }
    Ok(())
}

fn check_query_pool_range(first_query: u32, query_count: u32) -> bool {
    query_count <= MAX_QUERY_POOL_COUNT && first_query.checked_add(query_count).is_some()
}

fn validate_query_pool_range(
    opcode: u16,
    pool_id: ResourceId,
    first_query: u32,
    query_count: u32,
) -> GpuClientResult<()> {
    if !check_query_pool_range(first_query, query_count) {
        return Err(GpuClientError::Validation {
            opcode,
            resource_id: Some(pool_id),
            diagnostic: format!(
                "invalid query range first_query={first_query} query_count={query_count}"
            ),
        });
    }
    Ok(())
}

fn check_query_pool_results_lens(
    ready: bool,
    values_len: usize,
    availability_len: usize,
    query_count: u32,
) -> bool {
    let Ok(expected_max) = usize::try_from(query_count) else {
        return false;
    };
    values_len <= expected_max
        && availability_len <= expected_max
        && (!ready || values_len == expected_max)
}

fn validate_query_pool_results_response(
    pool_id: ResourceId,
    query_count: u32,
    resp: &QueryPoolResultsResponse,
) -> GpuClientResult<()> {
    if !check_query_pool_results_lens(
        resp.ready,
        resp.values.len(),
        resp.availability.len(),
        query_count,
    ) {
        return Err(GpuClientError::Validation {
            opcode: OP_GPU_QUERY_POOL_RESULTS,
            resource_id: Some(pool_id),
            diagnostic: format!(
                "malformed query pool results response: ready={} values={} availability={} query_count={query_count}",
                resp.ready,
                resp.values.len(),
                resp.availability.len(),
            ),
        });
    }
    Ok(())
}

// `IdNamespace` is referenced in doc-comments above; bring it into
// scope so rustdoc resolves it.
#[allow(unused_imports)]
use IdNamespace as _;

#[cfg(test)]
mod tests {
    use super::*;

    // The client's wire-talking paths can't be tested without a
    // server peer; that's covered by host-endpoint integration tests
    // (Phase 1.3). What CAN be tested here is the pure-state
    // helpers: ID allocation logic via the client's interface,
    // event-vs-response classification, etc.

    #[test]
    fn async_event_classification() {
        assert!(GpuClient::is_async_event(OP_GPU_FENCE_SIGNALED));
        assert!(GpuClient::is_async_event(OP_GPU_DEVICE_LOST));
        assert!(GpuClient::is_async_event(OP_GPU_VALIDATION_ERR));
        assert!(GpuClient::is_async_event(OP_GPU_BUNDLE_LOAD_ERR));

        // Request-response ops are NOT async events.
        assert!(!GpuClient::is_async_event(OP_GPU_HANDSHAKE));
        assert!(!GpuClient::is_async_event(OP_GPU_MEMORY_CREATE));
        assert!(!GpuClient::is_async_event(OP_GPU_WAIT_FENCE));
        assert!(!GpuClient::is_async_event(OP_GPU_SUBMIT_FRAME));
        assert!(!GpuClient::is_async_event(OP_GPU_QUERY_POOL_CREATE));
        assert!(!GpuClient::is_async_event(OP_GPU_QUERY_POOL_DESTROY));
        assert!(!GpuClient::is_async_event(OP_GPU_QUERY_POOL_RESET));
        assert!(!GpuClient::is_async_event(OP_GPU_QUERY_POOL_RESULTS));
    }

    #[test]
    fn protocol_version_constant_is_one() {
        // Locks the version; bump in lockstep with the spec.
        assert_eq!(PROTOCOL_VERSION, 1);
    }

    #[test]
    fn validate_buffer_range_rejects_small_chunk_u64_overflow() {
        let id = ResourceId::new(IdNamespace::IcdRuntime, 1);
        // Positive control: small reads/writes (<= MAX_INLINE_BUFFER_CHUNK) whose
        // offset + size overflows u64 must be rejected before wire transmission.
        assert!(matches!(
            validate_buffer_range(OP_GPU_BUFFER_READ, id, u64::MAX - 3, 4),
            Err(GpuClientError::Validation { opcode: OP_GPU_BUFFER_READ, .. })
        ));
        assert!(matches!(
            validate_buffer_range(OP_GPU_BUFFER_WRITE, id, u64::MAX - 3, 4),
            Err(GpuClientError::Validation { opcode: OP_GPU_BUFFER_WRITE, .. })
        ));
        assert_eq!(validate_buffer_range(OP_GPU_BUFFER_READ, id, u64::MAX - 4, 4).unwrap(), 4);
    }

    #[test]
    fn validate_buffer_read_response_rejects_mismatched_single_chunk_len() {
        let id = ResourceId::new(IdNamespace::IcdRuntime, 2);
        // Positive control: single-chunk read responses must match requested byte count.
        let short = BufferReadResponse { bytes: vec![1, 2], diagnostic: None };
        assert!(matches!(
            validate_buffer_read_response(id, 0, 4, &short),
            Err(GpuClientError::Validation { opcode: OP_GPU_BUFFER_READ, .. })
        ));
        let oversized = BufferReadResponse { bytes: vec![1, 2, 3, 4, 5], diagnostic: None };
        assert!(matches!(
            validate_buffer_read_response(id, 0, 4, &oversized),
            Err(GpuClientError::Validation { opcode: OP_GPU_BUFFER_READ, .. })
        ));
        let exact = BufferReadResponse { bytes: vec![1, 2, 3, 4], diagnostic: None };
        assert!(validate_buffer_read_response(id, 0, 4, &exact).is_ok());
    }

    #[test]
    fn validate_handshake_and_query_and_rt_helpers() {
        let ok_hs = HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: aqueduct_gpu::backends::BackendId::new(aqueduct_gpu::backends::GpuVendor::Software, 0),
            caps: 0,
            max_frame_bytes: 4096,
            max_fences_inflight: 16,
            profile: None,
        };
        assert!(validate_handshake_response(&ok_hs).is_ok());
        let bad_hs = HandshakeResponse { protocol_version: PROTOCOL_VERSION + 1, ..ok_hs };
        assert!(matches!(validate_handshake_response(&bad_hs), Err(GpuClientError::ProtocolMismatch { .. })));

        let pid = ResourceId::new(IdNamespace::IcdRuntime, 10);
        assert!(validate_query_pool_create_count(Some(pid), 0).is_err());
        assert!(validate_query_pool_create_count(Some(pid), MAX_QUERY_POOL_COUNT + 1).is_err());
        assert!(validate_query_pool_create_count(Some(pid), MAX_QUERY_POOL_COUNT).is_ok());
        assert!(validate_query_pool_range(OP_GPU_QUERY_POOL_RESET, pid, u32::MAX, 1).is_err());

        let rt_bad = RtShaderGroupHandlesResponse { handles: vec![0; 4], handle_size: 8, diagnostic: None };
        assert!(validate_rt_shader_group_handles_response(pid, 1, &rt_bad).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_buffer_range_validation_bounds() {
        let offset: u64 = kani::any();
        let size: u64 = kani::any();

        let res = check_buffer_range(offset, size);
        if usize::try_from(size).is_err() || offset.checked_add(size).is_none() {
            assert!(res.is_none());
        } else {
            let n = res.expect("valid range must succeed");
            assert_eq!(n as u64, size);
            assert_eq!(check_buffer_range(offset, size), Some(n));
        }
    }

    #[kani::proof]
    fn prove_buffer_read_response_length_check() {
        let expected_len: usize = kani::any();
        let actual_len: usize = kani::any();
        assert_eq!(
            check_buffer_read_response_len(expected_len, actual_len),
            actual_len == expected_len
        );
    }

    #[kani::proof]
    fn prove_query_pool_count_and_range_bounds() {
        let first_query: u32 = kani::any();
        let query_count: u32 = kani::any();

        let create_ok = check_query_pool_create_count(query_count);
        assert_eq!(create_ok, (1..=MAX_QUERY_POOL_COUNT).contains(&query_count));

        let range_ok = check_query_pool_range(first_query, query_count);
        assert_eq!(
            range_ok,
            query_count <= MAX_QUERY_POOL_COUNT && first_query.checked_add(query_count).is_some()
        );
    }

    #[kani::proof]
    fn prove_query_pool_results_response_bounds() {
        let query_count: u32 = kani::any();
        let ready: bool = kani::any();
        let val_len: usize = kani::any();
        let avail_len: usize = kani::any();

        let ok = check_query_pool_results_lens(ready, val_len, avail_len, query_count);
        let qc = usize::try_from(query_count).ok();
        let expected = qc.is_some_and(|m| val_len <= m && avail_len <= m && (!ready || val_len == m));
        assert_eq!(ok, expected);
    }

    #[kani::proof]
    fn prove_rt_shader_group_handles_response_bounds() {
        let group_count: u32 = kani::any();
        let handle_size: u32 = kani::any();
        let handles_len: usize = kani::any();

        let ok = check_rt_shader_group_handles_lens(group_count, handle_size, handles_len);
        let prod = usize::try_from(group_count)
            .ok()
            .and_then(|g| usize::try_from(handle_size).ok().and_then(|h| g.checked_mul(h)));
        let expected = !(group_count > 0 && handle_size == 0) && prod == Some(handles_len);
        assert_eq!(ok, expected);
    }

    #[kani::proof]
    fn prove_async_event_opcode_partition() {
        let op: u16 = kani::any();
        let is_ev = GpuClient::is_async_event(op);
        let expected = op == OP_GPU_FENCE_SIGNALED
            || op == OP_GPU_DEVICE_LOST
            || op == OP_GPU_VALIDATION_ERR
            || op == OP_GPU_BUNDLE_LOAD_ERR;
        assert_eq!(is_ev, expected);
    }
}
