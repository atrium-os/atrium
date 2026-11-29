//! Per-connection session — owns one aqueduct connection,
//! per-connection resource table, and the dispatch loop that handles
//! incoming envelopes.

use std::sync::Arc;

use anyhow::{Context, Result};
use aqueduct::envelope::flag;
use aqueduct::{Connection, Message};

use aqueduct_gpu::opcodes::*;
use aqueduct_gpu::payloads::*;
use aqueduct_gpu::CLASS_GPU;

use crate::backend::Backend;
use crate::resources::{
    BufferRecord, FenceRecord, ImageRecord, MemoryRecord, PipelineRecord,
    ResourceTable, SamplerRecord, ShaderRecord,
};
use crate::shader_cache::{CacheKey, LookupResult, ShaderCache};
use crate::tier2_registry::Tier2Registry;

// Bounds logical IDs retained by one checked worker, including allocations
// and fences, which do not themselves occupy F6 buffer/code slots.
const MAX_CHECKED_RESOURCES: usize = 1024;

/// One connection's worth of state. Constructed by the listener when
/// a guest connects.
pub struct Session {
    conn: Connection,
    table: ResourceTable,
    backend: Arc<dyn Backend>,
    /// Has the client completed the handshake yet? Pre-handshake
    /// clients are limited to OP_GPU_HANDSHAKE; anything else gets
    /// a validation error.
    handshake_done: bool,
    /// Monotonic timeline observed from the client's submits.
    last_timeline: u64,
    /// Optional warm-path shader cache. When `None`, every resolve
    /// misses and uploads aren't persisted; when `Some`, the cache
    /// is the source of truth.
    shader_cache: Option<Arc<ShaderCache>>,
    /// Compiler-version tag for cache keys. Currently 0; bump in
    /// lockstep with backend-shader-translator changes.
    compiler_version: u32,
    /// Optional Tier-2 software-shader registry. When attached,
    /// every successful SPIR-V upload also gets compiled through
    /// atrium-spv-loader so subsequent pipeline + draw ops can
    /// invoke the resulting `atrium_fs_main` / `atrium_vs_main`
    /// function pointer. Tier-2 failures are non-fatal at
    /// upload time — the protocol-level upload still succeeds and
    /// the ShaderRecord just records `tier2_id = None`.
    tier2_registry: Option<Arc<Tier2Registry>>,
    /// Path to the `spirv-opt` binary, or `None` to skip the
    /// SSA-rewrite pass.  When set, `handle_shader_upload`
    /// runs each incoming SPIR-V through `spirv-opt --ssa-
    /// rewrite --eliminate-dead-code-aggressive` before
    /// validate.  Critical for slangc output: slang emits
    /// `OpVariable Function` + `OpStore`/`OpLoad` for any
    /// non-trivial control flow (loops, branches with state),
    /// and atrium-spv-frontend has no in-tree mem2reg yet, so
    /// without this pass those shaders fail compile.  Arc 144.
    spirv_opt_binary: Option<std::path::PathBuf>,
}

impl Session {
    /// Construct a fresh session.
    pub fn new(conn: Connection, backend: Arc<dyn Backend>) -> Self {
        Self {
            conn,
            table: ResourceTable::new(),
            backend,
            handshake_done: false,
            last_timeline: 0,
            shader_cache: None,
            compiler_version: 0,
            tier2_registry: None,
            spirv_opt_binary: None,
        }
    }

    /// Attach a process-wide shader cache. Called by the listener
    /// before [`run`](Self::run) when the daemon was configured
    /// with one.
    pub fn set_shader_cache(&mut self, cache: Arc<ShaderCache>) {
        self.shader_cache = Some(cache);
    }

    /// Attach a process-wide Tier-2 software-shader registry.
    /// Every successful SPIR-V upload thereafter will also be
    /// compiled through atrium-spv-loader; the registry id lands
    /// on the [`ShaderRecord`] for downstream lookup.
    pub fn set_tier2_registry(&mut self, registry: Arc<Tier2Registry>) {
        self.tier2_registry = Some(registry);
    }

    /// Attach a path to a `spirv-opt` binary.  When set, every
    /// SPIR-V upload runs through `--ssa-rewrite --eliminate-
    /// dead-code-aggressive` before the validator -- promotes
    /// slangc's `OpVariable Function` to OpPhi-form SSA.
    pub fn set_spirv_opt_binary(&mut self, binary: std::path::PathBuf) {
        self.spirv_opt_binary = Some(binary);
    }

    /// Run the dispatch loop until the client disconnects or an
    /// unrecoverable error occurs. Logs each dispatched op at debug.
    /// Notify the backend that this session's resources have gone
    /// away.  Critical for backends with daemon-scoped state (most
    /// notably Tier2Backend's `buffers` map): without this, a
    /// session's BufferRecord would persist for the daemon's
    /// lifetime, and a subsequent session that happens to receive
    /// the same raw resource_id (per-session ResourceTable
    /// allocators reset on disconnect) would read back the stale
    /// bytes from the previous session's last write.
    ///
    /// Today only buffers carry the leak risk; other resources
    /// (memories, images, samplers, pipelines) either don't have
    /// daemon-scoped backend state or aren't read back through
    /// OP_GPU_BUFFER_READ.  Extend here as new wire-back paths
    /// land.
    fn cleanup(&mut self) {
        for id in self.table.buffer_ids().collect::<Vec<_>>() {
            self.backend.buffer_destroyed(id);
        }
    }

    /// Run the dispatch loop until the client disconnects or an
    /// unrecoverable error occurs. Logs each dispatched op at debug.
    pub fn run(mut self) -> Result<()> {
        loop {
            let m = match self.conn.recv_message() {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    log::info!("client disconnected (EOF)");
                    self.cleanup();
                    return Ok(());
                }
                Err(e) => {
                    log::warn!("recv error: {e}");
                    self.cleanup();
                    return Err(e).context("recv_message");
                }
            };

            if m.opcode_class != CLASS_GPU {
                log::warn!("unexpected class {} on aqueduct-gpu socket; closing",
                           m.opcode_class);
                return Ok(());
            }

            log::debug!("dispatch op={:#06x} flags={:#06x} payload_len={}",
                        m.op, m.flags, m.payload.len());

            if !self.handshake_done && m.op != OP_GPU_HANDSHAKE {
                self.send_validation_err(m.op, None,
                    "must complete OP_GPU_HANDSHAKE first")?;
                continue;
            }

            if let Err(e) = self.dispatch(m) {
                log::warn!("dispatch error: {e}");
            }
        }
    }

    fn dispatch(&mut self, m: Message) -> Result<()> {
        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            match m.op {
                OP_GPU_IMAGE_CREATE | OP_GPU_BUFFER_CREATE | OP_GPU_BUFFER_WRITE | OP_GPU_PIPELINE_CREATE | OP_GPU_FENCE_CREATE | OP_GPU_SUBMIT_FRAME => {
                    let outcome = self.checked_compute_mutation(&m).map_err(|e| e.to_string());
                    if m.flags & flag::RESPONSE_EXPECTED != 0 {
                        return self.send_response(m.op, &outcome);
                    }
                    return match outcome {
                        Ok(()) => Ok(()),
                        Err(why) => self.send_validation_err(m.op, None, &why),
                    };
                }
                OP_GPU_IMAGE_DESTROY if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_GRAPHICS != 0 => {}
                OP_GPU_HANDSHAKE | OP_GPU_MEMORY_CREATE | OP_GPU_MEMORY_DESTROY |
                OP_GPU_BUFFER_DESTROY | OP_GPU_BUFFER_READ | OP_GPU_SHADER_RESOLVE |
                OP_GPU_SHADER_UPLOAD | OP_GPU_PIPELINE_DESTROY |
                OP_GPU_FENCE_DESTROY | OP_GPU_WAIT_FENCE => {}
                _ => return self.send_validation_err(m.op, None, "unsupported by native compute executor"),
            }
        }
        match m.op {
            OP_GPU_HANDSHAKE          => self.handle_handshake(m),
            OP_GPU_MEMORY_CREATE      => self.handle_memory_create(m),
            OP_GPU_MEMORY_DESTROY     => self.handle_memory_destroy(m),
            OP_GPU_IMAGE_CREATE       => self.handle_image_create(m),
            OP_GPU_IMAGE_DESTROY      => self.handle_image_destroy(m),
            OP_GPU_IMAGE_WRITE        => self.handle_image_write(m),
            OP_GPU_IMAGE_WRITE_REGION => self.handle_image_write_region(m),
            OP_GPU_BUFFER_CREATE      => self.handle_buffer_create(m),
            OP_GPU_BUFFER_DESTROY     => self.handle_buffer_destroy(m),
            OP_GPU_BUFFER_WRITE       => self.handle_buffer_write(m),
            OP_GPU_BUFFER_READ        => self.handle_buffer_read(m),
            OP_GPU_SAMPLER_CREATE     => self.handle_sampler_create(m),
            OP_GPU_SAMPLER_DESTROY    => self.handle_sampler_destroy(m),
            OP_GPU_SHADER_RESOLVE     => self.handle_shader_resolve(m),
            OP_GPU_SHADER_UPLOAD      => self.handle_shader_upload(m),
            OP_GPU_PIPELINE_CREATE    => self.handle_pipeline_create(m),
            OP_GPU_PIPELINE_DESTROY   => self.handle_pipeline_destroy(m),
            OP_GPU_FENCE_CREATE       => self.handle_fence_create(m),
            OP_GPU_FENCE_DESTROY      => self.handle_fence_destroy(m),
            OP_GPU_SUBMIT_FRAME       => self.handle_submit_frame(m),
            OP_GPU_WAIT_FENCE         => self.handle_wait_fence(m),
            OP_GPU_SHARE_SURFACE      => self.handle_share_surface(m),
            OP_GPU_PRESENT            => self.handle_present(m),
            OP_GPU_BUNDLE_LOAD        => self.handle_bundle_load(m),
            OP_GPU_BUNDLE_UNLOAD      => self.handle_bundle_unload(m),
            other => {
                self.send_validation_err(other, None, "unknown op")?;
                Ok(())
            }
        }
    }

    // ─── Op handlers ──────────────────────────────────────────────

    /// A checked worker owns its session and acknowledges an operation only
    /// after its backend has accepted it. Reject missing and duplicate IDs
    /// before touching device resources or advertising a completed fence.
    fn checked_compute_mutation(&mut self, m: &Message) -> Result<()> {
        use anyhow::ensure;
        if matches!(m.op, OP_GPU_IMAGE_CREATE | OP_GPU_BUFFER_CREATE | OP_GPU_PIPELINE_CREATE | OP_GPU_FENCE_CREATE) {
            ensure!(self.table.live_count() < MAX_CHECKED_RESOURCES, "native session resource quota");
        }
        match m.op {
            OP_GPU_IMAGE_CREATE => {
                ensure!(self.backend.caps() & HandshakeResponse::CAPS_CHECKED_GRAPHICS != 0, "native graphics unavailable");
                let req: ImageCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.image_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.get_image(req.image_id).is_none(), "image already exists");
                ensure!(req.format == 37 && req.usage == 0x11 && req.depth == 1 && req.mip_levels == 1
                    && req.array_layers == 1 && (1..=64).contains(&req.width) && (1..=64).contains(&req.height),
                    "unsupported native image");
                let mem = self.table.get_memory(req.backing_region).context("image backing memory not in session")?;
                ensure!(req.region_offset == 0 && 4 * u64::from(req.width) * u64::from(req.height) <= mem.size
                    && !self.table.image_in_region(req.backing_region)
                    && !self.table.buffer_overlaps(req.backing_region, 0, mem.size), "native image requires dedicated backing");
                self.backend.image_create_checked(req.image_id, req.width, req.height).map_err(anyhow::Error::msg)?;
                self.table.insert_image(req.image_id, ImageRecord { backing_region: req.backing_region,
                    width: req.width, height: req.height, depth: req.depth, format: req.format });
            }
            OP_GPU_BUFFER_CREATE => {
                let req: BufferCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.buffer_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.get_buffer(req.buffer_id).is_none(), "buffer already exists");
                let memory = self.table.get_memory(req.backing_region).context("backing memory not in session")?;
                let end = req.region_offset.checked_add(req.size).filter(|&n| n <= memory.size)
                    .context("buffer exceeds backing memory")?;
                ensure!(!self.table.image_in_region(req.backing_region) && !self.table.buffer_overlaps(req.backing_region, req.region_offset, end),
                    "native worker cannot alias Vulkan memory");
                self.backend.buffer_create_checked(req.buffer_id, req.size).map_err(anyhow::Error::msg)?;
                self.table.insert_buffer(req.buffer_id, BufferRecord {
                    backing_region: req.backing_region, region_offset: req.region_offset, size: req.size,
                });
            }
            OP_GPU_BUFFER_WRITE => {
                let req: BufferWritePayload = postcard::from_bytes(&m.payload)?;
                let buf = self.table.get_buffer(req.buffer_id).context("buffer not in session")?;
                ensure!(req.offset.checked_add(req.bytes.len() as u64).is_some_and(|n| n <= buf.size),
                    "buffer write out of range");
                self.backend.buffer_write_bytes(req.buffer_id, req.offset, &req.bytes).map_err(anyhow::Error::msg)?;
            }
            OP_GPU_PIPELINE_CREATE => {
                let req: PipelineCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.pipeline_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.get_pipeline(req.pipeline_id).is_none(), "pipeline already exists");
                let shader = |id| self.table.get_shader(id).filter(|s| !s.spirv.is_empty())
                    .context("uploaded shader not in session");
                match (req.kind, req.shaders.as_slice()) {
                    (PipelineKind::Compute, [cs]) => {
                        let state = postcard::from_bytes(&req.state_blob).context("invalid compute state")?;
                        self.backend.register_compute_pipeline(req.pipeline_id, &shader(*cs)?.spirv, &state)
                            .map_err(anyhow::Error::msg)?;
                    }
                    (PipelineKind::Graphics, [vs, fs]) if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_GRAPHICS != 0 => {
                        let state = postcard::from_bytes(&req.state_blob).context("invalid graphics state")?;
                        self.backend.register_graphics_pipeline(req.pipeline_id, &shader(*vs)?.spirv, &shader(*fs)?.spirv, &state)
                            .map_err(anyhow::Error::msg)?;
                    }
                    _ => anyhow::bail!("unsupported native pipeline stages"),
                }
                self.table.insert_pipeline(req.pipeline_id, PipelineRecord { shaders: req.shaders });
            }
            OP_GPU_FENCE_CREATE => {
                let req: FenceCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.fence_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.fence_signalled(req.fence_id).is_none(), "fence already exists");
                self.table.insert_fence(req.fence_id);
            }
            OP_GPU_SUBMIT_FRAME => {
                let req: SubmitFramePayload = postcard::from_bytes(&m.payload)?;
                ensure!(self.table.fence_signalled(req.fence_id).is_some(), "fence not in session");
                ensure!(req.timeline > self.last_timeline, "non-monotonic submit");
                ensure!(req.command_buf.len() <= self.backend.max_frame_bytes() as usize, "frame exceeds executor limit");
                ensure!(self.backend.submit_frame_checked(req.fence_id, req.timeline, &req.command_buf)
                    .map_err(anyhow::Error::msg)?, "device fence did not complete");
                self.last_timeline = req.timeline;
                self.table.signal_fence(req.fence_id, req.timeline);
                if m.flags & flag::RESPONSE_EXPECTED == 0 {
                    self.send_event(OP_GPU_FENCE_SIGNALED, &FenceSignaledEvent {
                        fence_id: req.fence_id, timeline: req.timeline,
                    })?;
                }
            }
            _ => anyhow::bail!("unknown compute mutation"),
        }
        Ok(())
    }

    fn handle_handshake(&mut self, m: Message) -> Result<()> {
        let req: HandshakePayload = postcard::from_bytes(&m.payload)?;
        let resp = HandshakeResponse {
            protocol_version: req.protocol_version, // accept whatever the client asks
            backend: self.backend.identity(),
            caps: self.backend.caps(),
            max_frame_bytes: self.backend.max_frame_bytes(),
            max_fences_inflight: self.backend.max_fences_inflight(),
        };
        self.send_response(OP_GPU_HANDSHAKE, &resp)?;
        self.handshake_done = true;
        log::info!("handshake complete: client_kind={:?}, backend={}",
                   req.client_kind, self.backend.identity());
        Ok(())
    }

    fn handle_memory_create(&mut self, m: Message) -> Result<()> {
        let req: MemoryCreatePayload = postcard::from_bytes(&m.payload)?;
        let checked = self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0;
        let valid = ResourceTable::validate_namespace(req.region_id).and_then(|_| {
            if checked && (req.size == 0 || self.table.live_count() >= MAX_CHECKED_RESOURCES
                || self.table.get_memory(req.region_id).is_some()) {
                Err("invalid or duplicate memory region, or native session resource quota")
            } else { Ok(()) }
        });
        if let Err(why) = valid {
            if checked {
                return self.send_response(m.op, &Result::<MemoryCreateResponse, &str>::Err(why));
            }
            return self.send_validation_err(m.op, Some(req.region_id), why);
        }
        let token = self.backend.allocate_memory(req.size, req.usage as u8);
        self.table.insert_memory(req.region_id, MemoryRecord {
            size: req.size, usage: req.usage as u8, atrium_gpu_token: token,
        });
        let resp = MemoryCreateResponse {
            region_id: req.region_id,
            size: req.size,
            host_va_hint: 0,
            atrium_gpu_token: token,
        };
        if checked {
            self.send_response(m.op, &Result::<_, &str>::Ok(resp))
        } else {
            self.send_response(m.op, &resp)
        }
    }

    fn handle_memory_destroy(&mut self, m: Message) -> Result<()> {
        let req: MemoryDestroyPayload = postcard::from_bytes(&m.payload)?;
        self.table.remove_memory(req.region_id);
        Ok(())
    }

    fn handle_image_create(&mut self, m: Message) -> Result<()> {
        let req: ImageCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.image_id) {
            self.send_validation_err(OP_GPU_IMAGE_CREATE, Some(req.image_id), why)?;
            return Ok(());
        }
        self.table.insert_image(req.image_id, ImageRecord {
            backing_region: req.backing_region,
            width: req.width, height: req.height, depth: req.depth,
            format: req.format,
        });
        // Hand to the backend so it can allocate its per-image
        // state. Depth-format images go through the depth hook
        // (Vec<f32> storage); colour formats go through the
        // standard image_created hook (RGBA8 storage).
        // VkFormat depth/stencil values: D16_UNORM=124,
        // X8_D24_UNORM_PACK32=125, D32_SFLOAT=126, S8_UINT=127,
        // D16_UNORM_S8_UINT=128, D24_UNORM_S8_UINT=129,
        // D32_SFLOAT_S8_UINT=130.
        let is_depth_format = (124..=130).contains(&req.format);
        if is_depth_format {
            self.backend.depth_image_created(req.image_id, req.width, req.height);
        } else {
            self.backend.image_created_layered(
                req.image_id, req.width, req.height, req.array_layers.max(1));
            // Record the colour format so sampling interprets the
            // texels correctly (BGRA channel order, sRGB EOTF).
            self.backend.set_image_format(req.image_id, req.format);
        }
        Ok(())
    }

    fn handle_image_destroy(&mut self, m: Message) -> Result<()> {
        let req: ImageDestroyPayload = postcard::from_bytes(&m.payload)?;
        // Try both color + depth removal hooks; backends that
        // didn't allocate for this image no-op either way.
        let format = self.table.get_image(req.image_id).map(|r| r.format);
        self.table.remove_image(req.image_id);
        if matches!(format, Some(f) if (124..=130).contains(&f)) {
            self.backend.depth_image_destroyed(req.image_id);
        } else {
            self.backend.image_destroyed(req.image_id);
        }
        Ok(())
    }

    fn handle_image_write(&mut self, m: Message) -> Result<()> {
        let req: ImageWritePayload = postcard::from_bytes(&m.payload)?;
        if self.table.get_image(req.image_id).is_none() {
            self.send_validation_err(
                OP_GPU_IMAGE_WRITE, Some(req.image_id),
                "image not created on this session",
            )?;
            return Ok(());
        }
        if let Err(diag) = self.backend.image_write_pixels(
            req.image_id, req.row_pitch, &req.pixels,
        ) {
            self.send_validation_err(OP_GPU_IMAGE_WRITE, Some(req.image_id), &diag)?;
        }
        Ok(())
    }

    fn handle_image_write_region(&mut self, m: Message) -> Result<()> {
        let req: ImageWriteRegionPayload = postcard::from_bytes(&m.payload)?;
        if self.table.get_image(req.image_id).is_none() {
            self.send_validation_err(
                OP_GPU_IMAGE_WRITE_REGION, Some(req.image_id),
                "image not created on this session",
            )?;
            return Ok(());
        }
        if let Err(diag) = self.backend.image_write_region_pixels(
            req.image_id,
            req.dst_x, req.dst_y, req.width, req.height,
            req.row_pitch, &req.pixels,
        ) {
            self.send_validation_err(
                OP_GPU_IMAGE_WRITE_REGION, Some(req.image_id), &diag,
            )?;
        }
        Ok(())
    }

    fn handle_buffer_create(&mut self, m: Message) -> Result<()> {
        let req: BufferCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.buffer_id) {
            self.send_validation_err(OP_GPU_BUFFER_CREATE, Some(req.buffer_id), why)?;
            return Ok(());
        }
        self.table.insert_buffer(req.buffer_id, BufferRecord {
            backing_region: req.backing_region, region_offset: req.region_offset, size: req.size,
        });
        self.backend.buffer_created(req.buffer_id, req.size);
        Ok(())
    }

    fn handle_buffer_destroy(&mut self, m: Message) -> Result<()> {
        let req: BufferDestroyPayload = postcard::from_bytes(&m.payload)?;
        self.table.remove_buffer(req.buffer_id);
        self.backend.buffer_destroyed(req.buffer_id);
        Ok(())
    }

    fn handle_buffer_write(&mut self, m: Message) -> Result<()> {
        let req: BufferWritePayload = postcard::from_bytes(&m.payload)?;
        if self.table.get_buffer(req.buffer_id).is_none() {
            self.send_validation_err(
                OP_GPU_BUFFER_WRITE, Some(req.buffer_id),
                "buffer not created on this session",
            )?;
            return Ok(());
        }
        if let Err(diag) = self.backend.buffer_write_bytes(
            req.buffer_id, req.offset, &req.bytes,
        ) {
            self.send_validation_err(OP_GPU_BUFFER_WRITE, Some(req.buffer_id), &diag)?;
        }
        Ok(())
    }

    fn handle_buffer_read(&mut self, m: Message) -> Result<()> {
        let req: BufferReadPayload = postcard::from_bytes(&m.payload)?;
        // Two layers of validation -- buffer existence and
        // backend-level (offset/size, support).  Both report
        // diagnostics through the same response shape rather
        // than a separate validation_err event, because this op
        // is request/response and the caller is blocked on the
        // BufferReadResponse arrival.
        let resp = if self.table.get_buffer(req.buffer_id).is_none() {
            BufferReadResponse {
                bytes: Vec::new(),
                diagnostic: Some("buffer not created on this session".into()),
            }
        } else {
            match self.backend.buffer_read_bytes(
                req.buffer_id, req.offset, req.size,
            ) {
                Ok(bytes) => BufferReadResponse { bytes, diagnostic: None },
                Err(diag) => BufferReadResponse {
                    bytes: Vec::new(),
                    diagnostic: Some(diag),
                },
            }
        };
        self.send_response(OP_GPU_BUFFER_READ, &resp)
    }

    fn handle_sampler_create(&mut self, m: Message) -> Result<()> {
        let req: SamplerCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.sampler_id) {
            self.send_validation_err(OP_GPU_SAMPLER_CREATE, Some(req.sampler_id), why)?;
            return Ok(());
        }
        self.table.insert_sampler(req.sampler_id, SamplerRecord { _placeholder: () });
        self.backend.sampler_created(
            req.sampler_id,
            req.min_filter, req.mag_filter, req.mip_filter,
            req.address_modes,
            req.max_anisotropy, req.min_lod, req.max_lod,
            req.compare_enable, req.compare_op,
        );
        Ok(())
    }

    fn handle_sampler_destroy(&mut self, m: Message) -> Result<()> {
        let req: SamplerDestroyPayload = postcard::from_bytes(&m.payload)?;
        self.table.remove_sampler(req.sampler_id);
        self.backend.sampler_destroyed(req.sampler_id);
        Ok(())
    }

    fn handle_shader_resolve(&mut self, m: Message) -> Result<()> {
        let req: ShaderResolvePayload = postcard::from_bytes(&m.payload)?;

        // Native compilation requires the validated source in this session.
        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            return self.send_response(OP_GPU_SHADER_RESOLVE, &ShaderResolveResponse {
                bytecode_hash: req.bytecode_hash, status: ShaderResolveStatus::Miss, shader_id: None,
            });
        }

        let (status, shader_id) = match &self.shader_cache {
            None => (ShaderResolveStatus::Miss, None),
            Some(cache) => {
                let key = CacheKey {
                    bytecode_hash: req.bytecode_hash,
                    backend: req.backend,
                    compiler_version: self.compiler_version,
                    kind: req.kind,
                };
                match cache.lookup(&key) {
                    LookupResult::Hit(_) => {
                        // Bytes are cached; materialise a resource-id
                        // so the client can reference the shader.
                        // ID derivation: lower 24 bits of the hash.
                        let local = ((req.bytecode_hash[0] as u32) << 16)
                            | ((req.bytecode_hash[1] as u32) << 8)
                            |  (req.bytecode_hash[2] as u32);
                        let id = aqueduct_gpu::ids::ResourceId::new(
                            aqueduct_gpu::ids::IdNamespace::IcdRuntime,
                            local | 0x1,
                        );
                        self.table.insert_shader(id, ShaderRecord {
                            bytecode_hash: req.bytecode_hash,
                            // Cache-hit path doesn't see the
                            // raw SPIR-V bytes; Tier-2 compile
                            // requires UPLOAD to seed it.
                            // Future: extend the cache to
                            // record the Tier2 .so path too,
                            // so a RESOLVE hit can fast-path
                            // into dlopen without recompile.
                            tier2_id: None,
                            // Cache-hit doesn't carry raw SPIR-V; a
                            // hardware backend would need a fresh
                            // UPLOAD. (Future: cache the bytes too.)
                            spirv: Vec::new(),
                        });
                        (ShaderResolveStatus::Hit, Some(id))
                    }
                    LookupResult::Miss => (ShaderResolveStatus::Miss, None),
                    LookupResult::Error(e) => {
                        log::warn!("shader cache lookup error: {e}");
                        (ShaderResolveStatus::Miss, None)
                    }
                }
            }
        };

        let resp = ShaderResolveResponse {
            bytecode_hash: req.bytecode_hash,
            status,
            shader_id,
        };
        self.send_response(OP_GPU_SHADER_RESOLVE, &resp)
    }

    fn handle_shader_upload(&mut self, m: Message) -> Result<()> {
        let mut req: ShaderUploadPayload = postcard::from_bytes(&m.payload)?;

        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            use sha2::{Digest, Sha256};
            if !matches!(req.kind, ShaderKind::SpirV) || req.backend != self.backend.identity()
                || req.bytecode.len() > 64 * 1024 || self.table.live_count() >= MAX_CHECKED_RESOURCES
                || <[u8; 32]>::from(Sha256::digest(&req.bytecode)) != req.bytecode_hash {
                return self.send_response(OP_GPU_SHADER_UPLOAD, &ShaderUploadResponse {
                    bytecode_hash: req.bytecode_hash, shader_id: None,
                    diagnostic: "invalid native compute shader upload or session quota reached".into(),
                });
            }
        }

        // Native range proofs identify the original signed-fixture module. Validate the
        // normal annotated copy below, then give that backend the exact reviewed bytes.
        let retained_source = (self.backend.identity() == crate::tier3_rdna4::BACKEND_ID
            && self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0
            && crate::tier3_rdna4::RetainedStage::identify(&req.bytecode).is_some())
            .then(|| req.bytecode.clone());

        // Phase 2.0 gate: structural + policy validation. Applies to
        // SPIR-V only; NIR bypasses (atrium-mesa emits trusted NIR).
        if matches!(req.kind, ShaderKind::SpirV) {
            // Annotate first: inject MaxIterations into every
            // OpLoopMerge whose LoopControl mask lacks a literal-
            // bearing bit.  slangc doesn't emit MaxIterations
            // (it's a glslang/SPIR-V 1.4+ convention), so without
            // this every slang loop would be rejected by the
            // validator below.  The annotate step preserves Unroll/
            // DontUnroll and any existing literals; it only adds
            // MaxIterations when none was present.  64k is a
            // conservative cap well below the validator's 16M
            // ceiling but generous for any well-behaved kernel.
            const ANNOTATE_MAX_ITERS: u32 = 65_536;
            match crate::shader_annotate::annotate_loop_merges(
                &req.bytecode, ANNOTATE_MAX_ITERS,
            ) {
                Ok(report) => {
                    if report.patched > 0 {
                        log::debug!(
                            "annotated {} OpLoopMerge ({} already bounded)",
                            report.patched, report.already_bounded,
                        );
                        req.bytecode = report.bytes;
                    }
                }
                Err(e) => {
                    // Annotation rejected the bytecode shape -- let
                    // the validator below produce the canonical
                    // diagnostic from the original bytes.
                    log::debug!("annotate skipped (validator will diagnose): {e}");
                }
            }

            // SSA-rewrite: promote OpVariable Function +
            // OpStore/OpLoad to OpPhi-form SSA via spirv-opt
            // (--ssa-rewrite --eliminate-dead-code-aggressive).
            // Slang emits function-local variables for anything
            // beyond pure expressions; the atrium-spv-frontend
            // has no in-tree mem2reg yet, so without this the
            // shader fails compile downstream.  Off when the
            // daemon was started without `--spirv-opt-binary`,
            // since legacy tier-1 demos / pure-rspirv shaders
            // don't need it.
            if let Some(spirv_opt) = &self.spirv_opt_binary {
                match crate::shader_ssa::rewrite_to_ssa(
                    &req.bytecode, spirv_opt,
                ) {
                    Ok(out) => {
                        log::debug!(
                            "ssa-rewrite: {} -> {} bytes",
                            req.bytecode.len(), out.len(),
                        );
                        req.bytecode = out;
                    }
                    Err(e) => {
                        // Non-fatal: validator below will reject
                        // the original bytes if the shader needed
                        // the rewrite.  Log so the operator can
                        // diagnose missing tooling.
                        log::warn!("spirv-opt ssa-rewrite skipped: {e}");
                    }
                }
            }

            if let Err(e) = crate::shader_validator::validate_spirv(&req.bytecode) {
                let diag = format!("shader validator rejected upload: {e}");
                log::warn!("{diag}");
                let resp = ShaderUploadResponse {
                    bytecode_hash: req.bytecode_hash,
                    shader_id: None,
                    diagnostic: diag,
                };
                return self.send_response(OP_GPU_SHADER_UPLOAD, &resp);
            }
        }

        // Stub backend: accept everything that passed validation.
        // Real backends additionally run spirv-val (Phase 2.4) +
        // backend codegen. After validation, persist into the
        // shader cache so a future RESOLVE with the same key Hits.
        if let Some(cache) = &self.shader_cache {
            let key = CacheKey {
                bytecode_hash: req.bytecode_hash,
                backend: req.backend,
                compiler_version: self.compiler_version,
                kind: req.kind,
            };
            if let Err(e) = cache.insert(&key, &req.bytecode) {
                // Cache write failure is non-fatal — the upload still
                // succeeded for this session; only the warm-path
                // optimisation degrades.
                log::warn!("shader cache insert failed (warm path disabled for {:?}): {e}",
                           req.bytecode_hash);
            }
        }

        // Tier-2 compile path. If a Tier2Registry is attached and
        // this is SPIR-V, kick off (or hit) the atrium-spv-compile
        // pipeline. Failures are non-fatal: log + record
        // tier2_id=None. This means a client can mix Tier-2-
        // capable shaders with shaders we can't AOT compile yet
        // (vec3 perf paths, uncommon opcodes, etc.) without
        // breaking the upload contract.
        let tier2_id = if matches!(req.kind, ShaderKind::SpirV) {
            match &self.tier2_registry {
                Some(reg) => match reg.register(&req.bytecode) {
                    Ok(id) => Some(id),
                    Err(e) => {
                        log::warn!("Tier-2 compile failed (shader still accepted): {e}");
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };

        let shader_id = aqueduct_gpu::ids::ResourceId::new(
            aqueduct_gpu::ids::IdNamespace::IcdRuntime,
            (req.bytecode_hash[0] as u32) << 16 | (req.bytecode_hash[1] as u32) << 8 | 1,
        );
        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0
            && self.table.get_shader(shader_id).is_some_and(|old| old.bytecode_hash != req.bytecode_hash) {
            return self.send_response(OP_GPU_SHADER_UPLOAD, &ShaderUploadResponse {
                bytecode_hash: req.bytecode_hash, shader_id: None, diagnostic: "shader ID collision".into(),
            });
        }
        // Retain the (validated/annotated) SPIR-V so a hardware backend
        // can build a VkPipeline from it at pipeline-create. SPIR-V only.
        let retained_spirv = if matches!(req.kind, ShaderKind::SpirV) {
            retained_source.unwrap_or_else(|| std::mem::take(&mut req.bytecode))
        } else { Vec::new() };
        self.table.insert_shader(shader_id, ShaderRecord {
            bytecode_hash: req.bytecode_hash,
            tier2_id,
            spirv: retained_spirv,
        });
        let resp = ShaderUploadResponse {
            bytecode_hash: req.bytecode_hash,
            shader_id: Some(shader_id),
            diagnostic: String::new(),
        };
        self.send_response(OP_GPU_SHADER_UPLOAD, &resp)
    }

    fn handle_pipeline_create(&mut self, m: Message) -> Result<()> {
        let req: PipelineCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.pipeline_id) {
            self.send_validation_err(OP_GPU_PIPELINE_CREATE, Some(req.pipeline_id), why)?;
            return Ok(());
        }
        self.table.insert_pipeline(req.pipeline_id, PipelineRecord {
            shaders: req.shaders.clone(),
        });

        // Tier-2 auto-bind: for a graphics pipeline whose
        // bound fragment shader (index 1) has a recorded
        // tier2_id, tell the backend so draws against this
        // pipeline trigger Tier-2 shader execution. Other
        // pipeline kinds + shaders without a tier2_id are
        // silently skipped — backends that don't support
        // Tier-2 default-no-op on `bind_pipeline_tier2`.
        use aqueduct_gpu::payloads::PipelineKind;
        if matches!(req.kind, PipelineKind::Graphics) {
            if let Some(vs_sid) = req.shaders.first().copied() {
                if let Some(rec) = self.table.get_shader(vs_sid) {
                    if let Some(tier2) = rec.tier2_id {
                        self.backend.bind_pipeline_tier2_vs(req.pipeline_id, tier2);
                    }
                }
            }
            if let Some(frag_id) = req.shaders.get(1).copied() {
                if let Some(rec) = self.table.get_shader(frag_id) {
                    if let Some(tier2) = rec.tier2_id {
                        self.backend.bind_pipeline_tier2(req.pipeline_id, tier2);
                    }
                }
            }

            // Hardware (Tier-3) backends: hand the raw VS+FS SPIR-V so
            // they can build a native pipeline. Clone out of the table
            // first to release its borrow before calling the backend.
            // Default no-op on Tier-1/Tier-2 (they used the binds above).
            let vs_spirv = req.shaders.first().copied()
                .and_then(|sid| self.table.get_shader(sid))
                .map(|r| r.spirv.clone()).unwrap_or_default();
            let fs_spirv = req.shaders.get(1).copied()
                .and_then(|sid| self.table.get_shader(sid))
                .map(|r| r.spirv.clone()).unwrap_or_default();
            if !vs_spirv.is_empty() && !fs_spirv.is_empty() {
                self.backend.pipeline_created(req.pipeline_id, &vs_spirv, &fs_spirv);
            }

            // Opportunistically decode the state_blob as a
            // tier-2 pipeline blob. Failure means the guest
            // didn't supply tier-2 state -- not an error;
            // other backends carry their own state shapes.
            if !req.state_blob.is_empty() {
                if let Ok(blob) = postcard::from_bytes::<
                    aqueduct_gpu::Tier2PipelineStateBlob>(&req.state_blob)
                {
                    if let Err(diag) = blob.vertex_input.validate() {
                        self.send_validation_err(
                            OP_GPU_PIPELINE_CREATE, Some(req.pipeline_id),
                            &format!("vertex_input invalid: {diag}"),
                        )?;
                    } else {
                        self.backend.bind_pipeline_layout(
                            req.pipeline_id, blob.vertex_input);
                        self.backend.bind_pipeline_raster_state(
                            req.pipeline_id, blob.depth, blob.blend,
                            &blob.blend_extra,
                            blob.raster, blob.topology, blob.stencil,
                            blob.primitive_restart_enable);
                        // Note: `blob.vs_varying_bytes` is intentionally NOT
                        // trusted. The Tier-2 backend derives the per-vertex
                        // varying stride from the compiled VS itself when the
                        // VS is bound (see Tier2Backend::bind_pipeline_vs), so
                        // a client that miscomputes or omits it can no longer
                        // drive the daemon onto a null-`in_varyings` fault.
                        self.backend.bind_pipeline_fs_implicit_lod(
                            req.pipeline_id, blob.fs_uses_implicit_lod);
                        self.backend.bind_pipeline_sample_count(
                            req.pipeline_id, blob.sample_count);
                        self.backend.bind_pipeline_fs_derivatives(
                            req.pipeline_id, blob.fs_uses_derivatives);
                        self.backend.bind_pipeline_fs_writes_depth(
                            req.pipeline_id, blob.fs_writes_depth);
                    }
                }
            }
        } else if matches!(req.kind, PipelineKind::Compute) {
            // Compute pipelines: shaders[0] is the CS; the
            // state_blob (if present) is a Tier2ComputeStateBlob
            // carrying the workgroup local-size triple plus
            // VkSpecializationInfo-style spec-constant
            // overrides.  If the blob has non-empty
            // spec_overrides, re-register the underlying
            // SPIR-V through Tier2Registry::register_with_spec_overrides
            // so the specialised compile lands a distinct
            // Tier2ShaderId backed by the override-aware
            // compiled artifact.
            if let Some(cs_sid) = req.shaders.first().copied() {
                if let Some(rec) = self.table.get_shader(cs_sid) {
                    if let Some(tier2) = rec.tier2_id {
                        // Default workgroup size 1x1x1 if the
                        // guest didn't send a blob.
                        let cs_state = if req.state_blob.is_empty() {
                            aqueduct_gpu::Tier2ComputeStateBlob::default()
                        } else {
                            postcard::from_bytes::<
                                aqueduct_gpu::Tier2ComputeStateBlob,
                            >(&req.state_blob).unwrap_or_default()
                        };
                        let effective_tier2 = if cs_state.spec_overrides.is_empty() {
                            tier2
                        } else if let Some(registry) = &self.tier2_registry {
                            // Look up the original SPIR-V by
                            // the un-specialised id, then
                            // produce / fetch the specialised
                            // compile.  On any failure
                            // (missing SPIR-V, compile error)
                            // we fall back to the un-overridden
                            // shader so the pipeline still
                            // binds -- correctness will then
                            // be wrong but the app gets a
                            // visible degradation rather than
                            // a silent skip.
                            match registry.get_spirv(tier2) {
                                Some(spv) => {
                                    match registry.register_with_spec_overrides(
                                        &spv, &cs_state.spec_overrides) {
                                        Ok(specialised) => specialised,
                                        Err(e) => {
                                            log::warn!(
                                                "spec-constant specialisation failed \
                                                 ({e:?}); using un-specialised shader");
                                            tier2
                                        }
                                    }
                                }
                                None => {
                                    log::warn!(
                                        "spec-constant override requested but \
                                         original SPIR-V not retained for shader {tier2:?}");
                                    tier2
                                }
                            }
                        } else {
                            tier2
                        };
                        self.backend.bind_pipeline_tier2_compute(
                            req.pipeline_id, effective_tier2, cs_state);
                    }
                }
            }
        }
        Ok(())
    }

    fn handle_pipeline_destroy(&mut self, m: Message) -> Result<()> {
        let req: PipelineDestroyPayload = postcard::from_bytes(&m.payload)?;
        if self.table.remove_pipeline(req.pipeline_id) {
            self.backend.pipeline_destroyed(req.pipeline_id);
        }
        Ok(())
    }

    fn handle_fence_create(&mut self, m: Message) -> Result<()> {
        let req: FenceCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.fence_id) {
            self.send_validation_err(OP_GPU_FENCE_CREATE, Some(req.fence_id), why)?;
            return Ok(());
        }
        self.table.insert_fence(req.fence_id);
        Ok(())
    }

    fn handle_fence_destroy(&mut self, m: Message) -> Result<()> {
        let req: FenceDestroyPayload = postcard::from_bytes(&m.payload)?;
        self.table.remove_fence(req.fence_id);
        Ok(())
    }

    fn handle_submit_frame(&mut self, m: Message) -> Result<()> {
        let req: SubmitFramePayload = postcard::from_bytes(&m.payload)?;
        if req.timeline <= self.last_timeline && self.last_timeline > 0 {
            log::warn!("non-monotonic timeline: {} <= {}",
                       req.timeline, self.last_timeline);
        }
        self.last_timeline = req.timeline;
        let signal_now = self.backend.submit_frame(
            req.fence_id, req.timeline, &req.command_buf,
        );
        if signal_now {
            if self.table.signal_fence(req.fence_id, req.timeline) {
                self.send_event(OP_GPU_FENCE_SIGNALED, &FenceSignaledEvent {
                    fence_id: req.fence_id,
                    timeline: req.timeline,
                })?;
            } else {
                self.send_validation_err(
                    OP_GPU_SUBMIT_FRAME,
                    Some(req.fence_id),
                    "fence_id not created",
                )?;
            }
        }
        Ok(())
    }

    fn handle_wait_fence(&mut self, m: Message) -> Result<()> {
        let req: WaitFencePayload = postcard::from_bytes(&m.payload)?;
        let signalled = self.table.fence_signalled(req.fence_id).unwrap_or(false);
        let resp = WaitFenceResponse {
            fence_id: req.fence_id,
            signalled,
        };
        self.send_response(OP_GPU_WAIT_FENCE, &resp)
    }

    fn handle_share_surface(&mut self, m: Message) -> Result<()> {
        let req: ShareSurfacePayload = postcard::from_bytes(&m.payload)?;
        // Stub: produce a deterministic share token. Real backends
        // hand off the underlying image to frescod's surface-import path.
        let mut token = [0u8; 32];
        token[0] = 0xC0;
        token[1] = 0xDE;
        token[2..6].copy_from_slice(&req.image_id.raw().to_le_bytes());
        let resp = ShareSurfaceResponse { share_token: token };
        log::info!("share_surface image={} purpose={:?}",
                   req.image_id, req.purpose);
        self.send_response(OP_GPU_SHARE_SURFACE, &resp)
    }

    /// `OP_GPU_PRESENT` — forward to the backend's `present` hook.
    /// Backends route to their actual surface→window map (today
    /// just bumps a counter; frescod-aqueduct's installed
    /// backend can override to drive its per-window WindowSurface).
    fn handle_present(&mut self, m: Message) -> Result<()> {
        let req: PresentPayload = postcard::from_bytes(&m.payload)?;
        log::debug!("present image={} surface={} frame={}",
                   req.image_id, req.surface_id, req.frame_id);
        self.backend.present(req.image_id, req.surface_id, req.frame_id);
        Ok(())
    }

    fn handle_bundle_load(&mut self, m: Message) -> Result<()> {
        let req: BundleLoadPayload = postcard::from_bytes(&m.payload)?;
        // Stub: reject all bundle loads. Real impl walks the
        // manifest CAS, materialises declared resources, returns a
        // bundle_namespace tag.
        let resp = BundleLoadResponse {
            manifest_cas_hash: req.manifest_cas_hash,
            bundle_namespace: None,
        };
        self.send_event(OP_GPU_BUNDLE_LOAD_ERR, &BundleLoadErrEvent {
            manifest_cas_hash: req.manifest_cas_hash,
            bundle_local_id: 0,
            diagnostic: "stub backend does not materialise bundles yet".into(),
        })?;
        self.send_response(OP_GPU_BUNDLE_LOAD, &resp)
    }

    fn handle_bundle_unload(&mut self, _m: Message) -> Result<()> {
        // No bundles loaded by the stub.
        Ok(())
    }

    // ─── Wire helpers ─────────────────────────────────────────────

    fn send_response<T: serde::Serialize>(&mut self, op: u16, payload: &T) -> Result<()> {
        let bytes = postcard::to_stdvec(payload)?;
        self.conn.send_message(CLASS_GPU, op, flag::IS_RESPONSE, &bytes)?;
        Ok(())
    }

    fn send_event<T: serde::Serialize>(&mut self, op: u16, payload: &T) -> Result<()> {
        let bytes = postcard::to_stdvec(payload)?;
        self.conn.send_message(CLASS_GPU, op, flag::ASYNC_EVENT, &bytes)?;
        Ok(())
    }

    fn send_validation_err(
        &mut self,
        opcode: u16,
        resource_id: Option<aqueduct_gpu::ids::ResourceId>,
        diagnostic: &str,
    ) -> Result<()> {
        self.send_event(OP_GPU_VALIDATION_ERR, &ValidationErrEvent {
            opcode,
            resource_id,
            diagnostic: diagnostic.to_string(),
        })
    }
}

/// Workaround for unused-field lint on `FenceRecord` (re-export so
/// the symbol is referenced).
#[allow(dead_code)]
pub(crate) const _PIN_FENCE_RECORD: Option<FenceRecord> = None;
