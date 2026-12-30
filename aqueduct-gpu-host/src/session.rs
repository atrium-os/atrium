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
    AsRecord, BufferRecord, FenceRecord, ImageRecord, ImageViewRecord, MemoryRecord,
    PipelineRecord, QueryPoolRecord, ResourceTable, SamplerRecord, ShaderRecord,
};
use crate::shader_cache::{CacheKey, LookupResult, ShaderCache};
use crate::tier2_registry::Tier2Registry;

// Bounds logical IDs retained by one checked worker, including allocations
// and fences, which do not themselves occupy F6 buffer/code slots.
const MAX_CHECKED_RESOURCES: usize = 16384;
const MAX_QUERY_POOLS_PER_SESSION: usize = 64;
const MAX_QUERIES_PER_SESSION: u64 = 8192;

/// The LOD bounds every backend clamps a sampler's LOD to: `[0, 1000]`
/// (`VK_LOD_CLAMP_NONE` is 1000). Infinities clamp; NaN does not.
pub(crate) fn clamp_sampler_lod(v: f32) -> f32 {
    v.max(0.0).min(1000.0)
}

/// A sampler's LOD range is usable when neither bound is NaN and the
/// clamped range is not empty.
pub(crate) fn sampler_lod_range_ok(min_lod: f32, max_lod: f32) -> bool {
    !min_lod.is_nan() && !max_lod.is_nan() && clamp_sampler_lod(min_lod) <= clamp_sampler_lod(max_lod)
}

fn validate_frame_caps(caps: u64, command_buf: &[u8]) -> Result<(), String> {
    if (caps & HandshakeResponse::CAPS_MULTIVIEW_SUBPASS) != 0 {
        return Ok(());
    }
    let mut decoder = aqueduct_gpu::frame::FrameDecoder::new(command_buf);
    while let Ok(Some((op, _body))) = decoder.next() {
        if matches!(
            op,
            FrameOp::SetViewIndex | FrameOp::SetEvent | FrameOp::ResetEvent | FrameOp::WaitEvents
        ) {
            return Err(format!("FrameOp::{op:?} requires CAPS_MULTIVIEW_SUBPASS"));
        }
    }
    Ok(())
}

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
    /// A submit was refused. The Vulkan driver answers that with
    /// `VK_ERROR_DEVICE_LOST`, which is final, so every later submit is
    /// refused too and the client sees one consistent lost device.
    submit_lost: bool,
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
    /// Regions whose map fd went to the client (`OP_GPU_MEMORY_MAP_FD`): at
    /// most one fd each, and no image may bind them afterwards, since the
    /// client's mapping shows the region's own BO, not an image's storage.
    mapped_regions: std::collections::HashSet<aqueduct_gpu::ids::ResourceId>,
}

impl Session {
    /// Construct a fresh session.
    pub fn new(conn: Connection, backend: Arc<dyn Backend>) -> Self {
        Self {
            conn,
            table: ResourceTable::new(),
            backend,
            handshake_done: false,
            submit_lost: false,
            mapped_regions: std::collections::HashSet::new(),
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
        for id in self.table.query_pool_ids().collect::<Vec<_>>() {
            if self.table.remove_query_pool(id) {
                self.backend.destroy_query_pool(id);
            }
        }
        for id in self.table.as_ids().collect::<Vec<_>>() {
            if self.table.remove_as(id) {
                self.backend.as_destroyed(id);
            }
        }
        for id in self.table.buffer_ids().collect::<Vec<_>>() {
            if self.table.remove_buffer(id) {
                self.backend.buffer_destroyed(id);
            }
        }
        for id in self.table.image_view_ids().collect::<Vec<_>>() {
            if self.table.remove_image_view(id) {
                self.backend.image_view_destroyed(id);
            }
        }
        for (id, format) in self.table.image_entries().collect::<Vec<_>>() {
            if self.table.remove_image(id) {
                if (124..=130).contains(&format) {
                    self.backend.depth_image_destroyed(id);
                } else {
                    self.backend.image_destroyed(id);
                }
            }
        }
        for id in self.table.sampler_ids().collect::<Vec<_>>() {
            if self.table.remove_sampler(id) {
                self.backend.sampler_destroyed(id);
            }
        }
        for id in self.table.pipeline_ids().collect::<Vec<_>>() {
            if self.table.remove_pipeline(id) {
                self.backend.pipeline_destroyed(id);
            }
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
                self.cleanup();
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
            crate::broker::log_rdna4_isa_cache_delta(false);
        }
    }

    fn dispatch(&mut self, m: Message) -> Result<()> {
        let caps = self.backend.caps();
        if caps & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            match m.op {
                OP_GPU_IMAGE_CREATE | OP_GPU_IMAGE_VIEW_CREATE | OP_GPU_BUFFER_CREATE | OP_GPU_BUFFER_WRITE | OP_GPU_PIPELINE_CREATE | OP_GPU_FENCE_CREATE | OP_GPU_SUBMIT_FRAME => {
                    let outcome = if m.op == OP_GPU_SUBMIT_FRAME && self.submit_lost {
                        Err("device lost: an earlier submit was refused".to_string())
                    } else {
                        self.checked_compute_mutation(&m).map_err(|e| e.to_string())
                    };
                    if let Err(why) = &outcome {
                        log::warn!("refused op {:#06x}: {why}", m.op);
                        if m.op == OP_GPU_SUBMIT_FRAME {
                            self.submit_lost = true;
                        }
                    }
                    if m.flags & flag::RESPONSE_EXPECTED != 0 {
                        return self.send_response(m.op, &outcome);
                    }
                    return match outcome {
                        Ok(()) => Ok(()),
                        Err(why) => self.send_validation_err(m.op, None, &why),
                    };
                }
                OP_GPU_SAMPLER_CREATE
                    if m.flags & flag::RESPONSE_EXPECTED != 0
                        && caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0 =>
                {
                    let outcome = self.checked_compute_mutation(&m).map_err(|e| e.to_string());
                    return self.send_response(m.op, &outcome);
                }
                OP_GPU_QUERY_POOL_CREATE | OP_GPU_QUERY_POOL_RESET
                    if m.flags & flag::RESPONSE_EXPECTED != 0
                        && caps & HandshakeResponse::CAPS_GPU_QUERIES != 0 =>
                {
                    let outcome = self.checked_compute_mutation(&m).map_err(|e| e.to_string());
                    return self.send_response(m.op, &outcome);
                }
                OP_GPU_IMAGE_DESTROY
                    if caps & (HandshakeResponse::CAPS_CHECKED_GRAPHICS | HandshakeResponse::CAPS_FULL_GRAPHICS) != 0 => {}
                OP_GPU_IMAGE_VIEW_DESTROY
                    if caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0 => {}
                OP_GPU_IMAGE_WRITE
                | OP_GPU_IMAGE_WRITE_REGION
                | OP_GPU_SAMPLER_CREATE
                | OP_GPU_SAMPLER_DESTROY
                | OP_GPU_SHARE_SURFACE
                | OP_GPU_PRESENT
                    if caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0 => {}
                OP_GPU_BUFFER_DEVICE_ADDRESS
                    if caps & HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS != 0 => {}
                OP_GPU_AS_CREATE | OP_GPU_AS_DESTROY | OP_GPU_AS_BUILD_SIZES
                    if caps & (HandshakeResponse::CAPS_RAY_QUERY | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE) != 0 => {}
                OP_GPU_RT_PIPELINE_CREATE | OP_GPU_RT_SHADER_GROUP_HANDLES
                    if caps & HandshakeResponse::CAPS_RAY_TRACING_PIPELINE != 0 => {}
                OP_GPU_QUERY_POOL_CREATE
                | OP_GPU_QUERY_POOL_DESTROY
                | OP_GPU_QUERY_POOL_RESET
                | OP_GPU_QUERY_POOL_RESULTS
                    if caps & HandshakeResponse::CAPS_GPU_QUERIES != 0 => {}
                OP_GPU_HANDSHAKE | OP_GPU_MEMORY_CREATE | OP_GPU_MEMORY_DESTROY | OP_GPU_MEMORY_MAP_FD |
                OP_GPU_BUFFER_DESTROY | OP_GPU_BUFFER_READ | OP_GPU_SHADER_RESOLVE |
                OP_GPU_SHADER_UPLOAD | OP_GPU_PIPELINE_DESTROY |
                OP_GPU_FENCE_DESTROY | OP_GPU_WAIT_FENCE => {}
                _ => return self.send_validation_err(m.op, None, "unsupported by native compute executor"),
            }
        }
        match m.op {
            OP_GPU_HANDSHAKE               => self.handle_handshake(m),
            OP_GPU_MEMORY_CREATE           => self.handle_memory_create(m),
            OP_GPU_MEMORY_DESTROY          => self.handle_memory_destroy(m),
            OP_GPU_MEMORY_MAP_FD           => self.handle_memory_map_fd(m),
            OP_GPU_IMAGE_CREATE            => self.handle_image_create(m),
            OP_GPU_IMAGE_DESTROY           => self.handle_image_destroy(m),
            OP_GPU_IMAGE_VIEW_CREATE       => self.handle_image_view_create(m),
            OP_GPU_IMAGE_VIEW_DESTROY      => self.handle_image_view_destroy(m),
            OP_GPU_IMAGE_WRITE             => self.handle_image_write(m),
            OP_GPU_IMAGE_WRITE_REGION      => self.handle_image_write_region(m),
            OP_GPU_BUFFER_CREATE           => self.handle_buffer_create(m),
            OP_GPU_BUFFER_DESTROY          => self.handle_buffer_destroy(m),
            OP_GPU_BUFFER_WRITE            => self.handle_buffer_write(m),
            OP_GPU_BUFFER_READ             => self.handle_buffer_read(m),
            OP_GPU_BUFFER_DEVICE_ADDRESS   => self.handle_buffer_device_address(m),
            OP_GPU_SAMPLER_CREATE          => self.handle_sampler_create(m),
            OP_GPU_SAMPLER_DESTROY         => self.handle_sampler_destroy(m),
            OP_GPU_SHADER_RESOLVE          => self.handle_shader_resolve(m),
            OP_GPU_SHADER_UPLOAD           => self.handle_shader_upload(m),
            OP_GPU_PIPELINE_CREATE         => self.handle_pipeline_create(m),
            OP_GPU_PIPELINE_DESTROY        => self.handle_pipeline_destroy(m),
            OP_GPU_FENCE_CREATE            => self.handle_fence_create(m),
            OP_GPU_FENCE_DESTROY           => self.handle_fence_destroy(m),
            OP_GPU_AS_CREATE               => self.handle_as_create(m),
            OP_GPU_AS_DESTROY              => self.handle_as_destroy(m),
            OP_GPU_AS_BUILD_SIZES          => self.handle_as_build_sizes(m),
            OP_GPU_RT_PIPELINE_CREATE      => self.handle_rt_pipeline_create(m),
            OP_GPU_RT_SHADER_GROUP_HANDLES => self.handle_rt_shader_group_handles(m),
            OP_GPU_QUERY_POOL_CREATE       => self.handle_query_pool_create(m),
            OP_GPU_QUERY_POOL_DESTROY      => self.handle_query_pool_destroy(m),
            OP_GPU_QUERY_POOL_RESET        => self.handle_query_pool_reset(m),
            OP_GPU_QUERY_POOL_RESULTS      => self.handle_query_pool_results(m),
            OP_GPU_SUBMIT_FRAME            => self.handle_submit_frame(m),
            OP_GPU_WAIT_FENCE              => self.handle_wait_fence(m),
            OP_GPU_SHARE_SURFACE           => self.handle_share_surface(m),
            OP_GPU_PRESENT                 => self.handle_present(m),
            OP_GPU_BUNDLE_LOAD             => self.handle_bundle_load(m),
            OP_GPU_BUNDLE_UNLOAD           => self.handle_bundle_unload(m),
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
        if matches!(m.op, OP_GPU_IMAGE_CREATE | OP_GPU_IMAGE_VIEW_CREATE | OP_GPU_BUFFER_CREATE | OP_GPU_PIPELINE_CREATE | OP_GPU_FENCE_CREATE) {
            ensure!(self.table.live_count() < MAX_CHECKED_RESOURCES, "native session resource quota");
        }
        match m.op {
            OP_GPU_IMAGE_CREATE => {
                let caps = self.backend.caps();
                ensure!(
                    caps & (HandshakeResponse::CAPS_CHECKED_GRAPHICS | HandshakeResponse::CAPS_FULL_GRAPHICS) != 0,
                    "native graphics unavailable"
                );
                let req: ImageCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.image_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.get_image(req.image_id).is_none(), "image already exists");
                // An attachment or descriptor id names an image or a view:
                // the two never share one.
                ensure!(self.table.get_image_view(req.image_id).is_none(), "id already used by an image view");
                let mem = self.table.get_memory(req.backing_region).context("image backing memory not in session")?;
                ensure!(
                    !self.mapped_regions.contains(&req.backing_region),
                    "an image cannot bind memory the client maps directly"
                );
                if caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0 {
                    ensure!(
                        matches!(req.samples, 0 | 1 | 4),
                        "unsupported image sample count"
                    );
                    ensure!(
                        req.samples != 4 || (caps & HandshakeResponse::CAPS_MSAA_4X != 0),
                        "4x MSAA image requires CAPS_MSAA_4X"
                    );
                    if let Ok(fmt) = aqueduct_gpu::payloads::WireImageFormat::try_from(req.format) {
                        ensure!(
                            !fmt.is_bc() || (caps & HandshakeResponse::CAPS_BC_FORMATS != 0),
                            "BC compressed image format requires CAPS_BC_FORMATS"
                        );
                    }
                    let footprint = crate::tier3_rdna4::direct_wave_a::compute_image_footprint(&req)
                        .map_err(anyhow::Error::msg)?;
                    let end = req
                        .region_offset
                        .checked_add(footprint.alloc_bytes)
                        .filter(|&e| e <= mem.size)
                        .context("image exceeds backing memory")?;
                    ensure!(
                        !self.table.buffer_overlaps(req.backing_region, req.region_offset, end),
                        "native image cannot alias backing buffer"
                    );
                    self.backend.image_create_full(req.image_id, &req).map_err(anyhow::Error::msg)?;
                } else {
                    ensure!(req.format == 37 && req.usage == 0x11 && req.depth == 1 && req.mip_levels == 1
                        && req.array_layers == 1 && matches!(req.samples, 0 | 1)
                        && (1..=64).contains(&req.width) && (1..=64).contains(&req.height),
                        "unsupported native image");
                    ensure!(req.region_offset == 0 && 4 * u64::from(req.width) * u64::from(req.height) <= mem.size
                        && !self.table.image_in_region(req.backing_region)
                        && !self.table.buffer_overlaps(req.backing_region, 0, mem.size), "native image requires dedicated backing");
                    self.backend.image_create_checked(req.image_id, req.width, req.height).map_err(anyhow::Error::msg)?;
                }
                self.table.insert_image(req.image_id, ImageRecord {
                    backing_region: req.backing_region,
                    width: req.width,
                    height: req.height,
                    depth: req.depth,
                    mip_levels: req.mip_levels,
                    array_layers: req.array_layers,
                    format: req.format,
                });
            }
            OP_GPU_IMAGE_VIEW_CREATE => {
                let caps = self.backend.caps();
                ensure!(
                    caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0,
                    "native image views require full graphics"
                );
                let req: ImageViewCreatePayload = postcard::from_bytes(&m.payload)?;
                self.validate_and_insert_image_view(&req).map_err(anyhow::Error::msg)?;
            }
            OP_GPU_SAMPLER_CREATE => {
                let req: SamplerCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.sampler_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.live_count() < MAX_CHECKED_RESOURCES, "native session resource quota");
                self.backend.sampler_create_checked(req.sampler_id, &req).map_err(anyhow::Error::msg)?;
                self.table.insert_sampler(req.sampler_id, SamplerRecord { _placeholder: () });
            }
            OP_GPU_BUFFER_CREATE => {
                let req: BufferCreatePayload = postcard::from_bytes(&m.payload)?;
                ResourceTable::validate_namespace(req.buffer_id).map_err(anyhow::Error::msg)?;
                ensure!(self.table.get_buffer(req.buffer_id).is_none(), "buffer already exists");
                let memory = self.table.get_memory(req.backing_region).context("backing memory not in session")?;
                let _end = req.region_offset.checked_add(req.size).filter(|&n| n <= memory.size)
                    .context("buffer exceeds backing memory")?;
                ensure!(!self.table.image_in_region(req.backing_region),
                    "native worker cannot alias Vulkan image memory");
                self.backend
                    .buffer_create_checked_in_region(
                        req.buffer_id,
                        req.size,
                        req.backing_region,
                        req.region_offset,
                        memory.size,
                        memory.usage,
                    )
                    .map_err(anyhow::Error::msg)?;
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
                    (PipelineKind::Graphics, [vs, fs])
                        if self.backend.caps() & (HandshakeResponse::CAPS_CHECKED_GRAPHICS | HandshakeResponse::CAPS_FULL_GRAPHICS) != 0 =>
                    {
                        let state = if req.state_blob.is_empty()
                            && self.backend.caps() & HandshakeResponse::CAPS_FULL_GRAPHICS != 0
                        {
                            aqueduct_gpu::Tier2PipelineStateBlob::default()
                        } else {
                            postcard::from_bytes(&req.state_blob).context("invalid graphics state")?
                        };
                        if self.backend.caps() & HandshakeResponse::CAPS_FULL_GRAPHICS != 0 {
                            state.vertex_input.validate_vulkan().map_err(anyhow::Error::msg)?;
                        } else {
                            state.vertex_input.validate().map_err(anyhow::Error::msg)?;
                        }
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
            OP_GPU_QUERY_POOL_CREATE => {
                let caps = self.backend.caps();
                ensure!(caps & HandshakeResponse::CAPS_GPU_QUERIES != 0, "GPU queries unavailable");
                let req: QueryPoolCreatePayload = postcard::from_bytes(&m.payload)?;
                self.validate_and_create_query_pool(&req).map_err(anyhow::Error::msg)?;
            }
            OP_GPU_QUERY_POOL_RESET => {
                let caps = self.backend.caps();
                ensure!(caps & HandshakeResponse::CAPS_GPU_QUERIES != 0, "GPU queries unavailable");
                let req: QueryPoolResetPayload = postcard::from_bytes(&m.payload)?;
                self.validate_and_reset_query_pool(&req).map_err(anyhow::Error::msg)?;
            }
            OP_GPU_SUBMIT_FRAME => {
                let req: SubmitFramePayload = postcard::from_bytes(&m.payload)?;
                ensure!(self.table.fence_signalled(req.fence_id).is_some(), "fence not in session");
                ensure!(req.timeline > self.last_timeline, "non-monotonic submit");
                ensure!(req.command_buf.len() <= self.backend.max_frame_bytes() as usize, "frame exceeds executor limit");
                validate_frame_caps(self.backend.caps(), &req.command_buf)
                    .map_err(anyhow::Error::msg)?;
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
            profile: Some(self.backend.profile()),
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
        if let Err(why) = self.backend.memory_region_created(req.region_id, req.size, req.usage as u8) {
            if checked {
                return self.send_response(m.op, &Result::<MemoryCreateResponse, String>::Err(why));
            }
            return self.send_validation_err(m.op, Some(req.region_id), &why);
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
        if self.table.get_memory(req.region_id).is_some() {
            self.backend.memory_region_destroyed(req.region_id);
        }
        self.mapped_regions.remove(&req.region_id);
        self.table.remove_memory(req.region_id);
        Ok(())
    }

    fn handle_memory_map_fd(&mut self, m: Message) -> Result<()> {
        use std::os::fd::AsRawFd;
        let req: MemoryMapFdPayload = postcard::from_bytes(&m.payload)?;
        let answer = match self.table.get_memory(req.region_id) {
            None => Err("memory not in session".to_string()),
            Some(_) if self.mapped_regions.contains(&req.region_id) => {
                Err("this memory's map fd was handed out already".to_string())
            }
            Some(_) if self.table.image_in_region(req.region_id) => Err("the memory holds an image".to_string()),
            Some(mem) => {
                let size = mem.size;
                match self.backend.memory_region_map_fd(req.region_id) {
                    Ok(Some((fd, mapped))) if mapped >= size => Ok((fd, mapped)),
                    Ok(Some(_)) => Err("the map fd covers less than the memory".to_string()),
                    Ok(None) => Err("no direct mapping for this memory".to_string()),
                    Err(e) => Err(e),
                }
            }
        };
        match answer {
            Ok((fd, size)) => {
                let bytes = postcard::to_stdvec(&Result::<MemoryMapFdResponse, String>::Ok(MemoryMapFdResponse {
                    region_id: req.region_id,
                    size,
                }))?;
                self.conn.send_message_with_fds(CLASS_GPU, m.op, flag::IS_RESPONSE, &bytes, &[fd.as_raw_fd()])?;
                self.mapped_regions.insert(req.region_id);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("direct-map: a map fd went to a client ({size} bytes)"));
                Ok(())
            }
            Err(why) => self.send_response(m.op, &Result::<MemoryMapFdResponse, String>::Err(why)),
        }
    }

    fn handle_image_create(&mut self, m: Message) -> Result<()> {
        let req: ImageCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = ResourceTable::validate_namespace(req.image_id) {
            self.send_validation_err(OP_GPU_IMAGE_CREATE, Some(req.image_id), why)?;
            return Ok(());
        }
        if self.mapped_regions.contains(&req.backing_region) {
            self.send_validation_err(OP_GPU_IMAGE_CREATE, Some(req.image_id),
                "an image cannot bind memory the client maps directly")?;
            return Ok(());
        }
        self.table.insert_image(req.image_id, ImageRecord {
            backing_region: req.backing_region,
            width: req.width, height: req.height, depth: req.depth,
            mip_levels: req.mip_levels.max(1), array_layers: req.array_layers.max(1),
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
                req.image_id,
                req.width,
                req.height,
                req.depth.max(req.array_layers).max(1),
            );
            // Record the colour format so sampling interprets the
            // texels correctly (BGRA channel order, sRGB EOTF).
            self.backend.set_image_format(req.image_id, req.format);
        }
        Ok(())
    }

    fn validate_and_insert_image_view(&mut self, req: &ImageViewCreatePayload) -> Result<(), String> {
        ResourceTable::validate_namespace(req.view_id).map_err(str::to_string)?;
        if self.table.get_image_view(req.view_id).is_some() {
            return Err("image view already exists".into());
        }
        if self.table.get_image(req.view_id).is_some() {
            return Err("id already used by an image".into());
        }
        let img = self
            .table
            .get_image(req.image_id)
            .ok_or_else(|| "image view target image not in session".to_string())?;
        if req.level_count < 1 || req.layer_count < 1 {
            return Err("image view must span >= 1 mip and >= 1 layer".into());
        }
        if req
            .base_mip_level
            .checked_add(req.level_count)
            .is_none_or(|e| e > img.mip_levels)
        {
            return Err("image view mip range out of bounds".into());
        }
        if req
            .base_array_layer
            .checked_add(req.layer_count)
            .is_none_or(|e| e > img.array_layers)
        {
            return Err("image view layer range out of bounds".into());
        }
        if req.view_type == WireImageViewType::Cube
            && (req.layer_count < 6 || req.layer_count % 6 != 0)
        {
            return Err("Cube image view requires multiple-of-6 layers".into());
        }
        if req.view_type == WireImageViewType::Tex3D
            && (req.base_array_layer != 0 || req.layer_count != 1)
        {
            return Err("3D image view requires base_array_layer == 0 and layer_count == 1".into());
        }
        if req.view_type == WireImageViewType::Tex1D
            && (img.height != 1 || img.depth != 1 || req.layer_count != 1)
        {
            return Err("1D image view requires height == 1, depth == 1, and layer_count == 1".into());
        }
        if req.view_type == WireImageViewType::Tex1DArray && (img.height != 1 || img.depth != 1) {
            return Err("1D array image view requires height == 1 and depth == 1".into());
        }
        self.backend.image_view_create(req)?;
        self.table.insert_image_view(
            req.view_id,
            ImageViewRecord {
                image_id: req.image_id,
                view_type: req.view_type,
                format: req.format,
                base_mip_level: req.base_mip_level,
                level_count: req.level_count,
                base_array_layer: req.base_array_layer,
                layer_count: req.layer_count,
                components: req.components,
                aspect_mask: req.aspect_mask,
            },
        );
        Ok(())
    }

    fn handle_image_destroy(&mut self, m: Message) -> Result<()> {
        let req: ImageDestroyPayload = postcard::from_bytes(&m.payload)?;
        // Gate backend destruction on session ownership.
        let format = self.table.get_image(req.image_id).map(|r| r.format);
        if self.table.remove_image(req.image_id) {
            for view_id in self.table.remove_image_views_for_image(req.image_id) {
                self.backend.image_view_destroyed(view_id);
            }
            if matches!(format, Some(f) if (124..=130).contains(&f)) {
                self.backend.depth_image_destroyed(req.image_id);
            } else {
                self.backend.image_destroyed(req.image_id);
            }
        }
        Ok(())
    }

    fn handle_image_view_create(&mut self, m: Message) -> Result<()> {
        let req: ImageViewCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = self.validate_and_insert_image_view(&req) {
            self.send_validation_err(OP_GPU_IMAGE_VIEW_CREATE, Some(req.view_id), &why)?;
        }
        Ok(())
    }

    fn handle_image_view_destroy(&mut self, m: Message) -> Result<()> {
        let req: ImageViewDestroyPayload = postcard::from_bytes(&m.payload)?;
        if self.table.remove_image_view(req.view_id) {
            self.backend.image_view_destroyed(req.view_id);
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
        if self.table.as_references_buffer(req.buffer_id) {
            self.send_validation_err(
                OP_GPU_BUFFER_DESTROY,
                Some(req.buffer_id),
                "cannot destroy buffer while live acceleration structure references it",
            )?;
            return Ok(());
        }
        if self.table.remove_buffer(req.buffer_id) {
            self.backend.buffer_destroyed(req.buffer_id);
        }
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
        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0
            && self.table.live_count() >= MAX_CHECKED_RESOURCES
        {
            self.send_validation_err(
                OP_GPU_SAMPLER_CREATE,
                Some(req.sampler_id),
                "native session resource quota",
            )?;
            return Ok(());
        }
        // Vulkan allows infinite LOD bounds (the backends clamp them);
        // a NaN one, or a range that is empty once clamped, is refused.
        if !sampler_lod_range_ok(req.min_lod, req.max_lod) {
            self.send_validation_err(OP_GPU_SAMPLER_CREATE, Some(req.sampler_id), "sampler LOD range is NaN or empty")?;
            return Ok(());
        }
        if let Err(diag) = self.backend.sampler_create_checked(req.sampler_id, &req) {
            self.send_validation_err(OP_GPU_SAMPLER_CREATE, Some(req.sampler_id), &diag)?;
            return Ok(());
        }
        self.table.insert_sampler(req.sampler_id, SamplerRecord { _placeholder: () });
        Ok(())
    }

    fn handle_sampler_destroy(&mut self, m: Message) -> Result<()> {
        let req: SamplerDestroyPayload = postcard::from_bytes(&m.payload)?;
        if self.table.remove_sampler(req.sampler_id) {
            self.backend.sampler_destroyed(req.sampler_id);
        }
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
                        // ID derivation: 28 bits of the hash (IcdRuntime local_id range).
                        let local = ((req.bytecode_hash[0] as u32) << 20)
                            | ((req.bytecode_hash[1] as u32) << 12)
                            | ((req.bytecode_hash[2] as u32) << 4)
                            | ((req.bytecode_hash[3] as u32) & 0xF);
                        let id = aqueduct_gpu::ids::ResourceId::new(
                            aqueduct_gpu::ids::IdNamespace::IcdRuntime,
                            local | 0x1,
                        );
                        if self.table.get_shader(id).is_some_and(|old| old.bytecode_hash != req.bytecode_hash) {
                            (ShaderResolveStatus::Miss, None)
                        } else {
                            self.table.insert_shader(id, ShaderRecord {
                                bytecode_hash: req.bytecode_hash,
                                tier2_id: None,
                                tier2_error: None,
                                spirv: Vec::new(),
                            });
                            (ShaderResolveStatus::Hit, Some(id))
                        }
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

        let caps = self.backend.caps();
        let max_bytes = if caps & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            if caps
                & (HandshakeResponse::CAPS_FULL_GRAPHICS
                    | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE)
                != 0
            {
                512 * 1024
            } else {
                64 * 1024
            }
        } else {
            crate::shader_validator::MAX_MODULE_BYTES
        };
        if req.bytecode.len() > max_bytes {
            return self.send_response(OP_GPU_SHADER_UPLOAD, &ShaderUploadResponse {
                bytecode_hash: req.bytecode_hash, shader_id: None,
                diagnostic: format!("shader bytecode exceeds max {} bytes", max_bytes),
            });
        }
        if caps & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0 {
            use sha2::{Digest, Sha256};
            if !matches!(req.kind, ShaderKind::SpirV) || req.backend != self.backend.identity()
                || self.table.live_count() >= MAX_CHECKED_RESOURCES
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

            let caps = self.backend.caps();
            let validator_opts = crate::shader_validator::ValidatorOptions {
                allow_rt_pipeline: caps & HandshakeResponse::CAPS_RAY_TRACING_PIPELINE != 0,
                allow_ray_query: caps & HandshakeResponse::CAPS_RAY_QUERY != 0,
                allow_bda: caps & HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS != 0,
                allow_descriptor_indexing: caps & HandshakeResponse::CAPS_DESCRIPTOR_INDEXING != 0,
                allow_shader_i64_f16: caps & HandshakeResponse::CAPS_SHADER_I64_F16 != 0,
                allow_msaa_4x: caps & HandshakeResponse::CAPS_MSAA_4X != 0,
                allow_i8_i16_dot: caps & HandshakeResponse::CAPS_SHADER_I8_I16_DOT != 0,
                allow_terminate_invocation: caps & HandshakeResponse::CAPS_FULL_GRAPHICS != 0,
                allow_multiview_subpass: caps & HandshakeResponse::CAPS_MULTIVIEW_SUBPASS != 0,
            };
            if let Err(e) = crate::shader_validator::validate_spirv_with_options(
                &req.bytecode,
                &validator_opts,
            ) {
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
        let (tier2_id, tier2_error) = if matches!(req.kind, ShaderKind::SpirV) {
            match &self.tier2_registry {
                Some(reg) => match reg.register(&req.bytecode) {
                    Ok(id) => (Some(id), None),
                    Err(e) => {
                        log::warn!("Tier-2 compile failed (shader still accepted): {e}");
                        (None, Some(format!("{e}")))
                    }
                },
                None => (None, None),
            }
        } else {
            (None, None)
        };

        let local = ((req.bytecode_hash[0] as u32) << 20)
            | ((req.bytecode_hash[1] as u32) << 12)
            | ((req.bytecode_hash[2] as u32) << 4)
            | ((req.bytecode_hash[3] as u32) & 0xF);
        let shader_id = aqueduct_gpu::ids::ResourceId::new(
            aqueduct_gpu::ids::IdNamespace::IcdRuntime,
            local | 0x1,
        );
        if self.table.get_shader(shader_id).is_some_and(|old| old.bytecode_hash != req.bytecode_hash) {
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
            tier2_error,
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

        if self.backend.executes_tier2_shaders() {
            let failed = req.shaders.iter().find_map(|sid| {
                self.table.get_shader(*sid).and_then(|r| r.tier2_error.clone())
            });
            if let Some(why) = failed {
                self.send_validation_err(
                    OP_GPU_PIPELINE_CREATE,
                    Some(req.pipeline_id),
                    &format!("a shader of this pipeline did not compile for the CPU executor: {why}"),
                )?;
                return Ok(());
            }
        }

        use aqueduct_gpu::payloads::PipelineKind;
        if matches!(req.kind, PipelineKind::Graphics) {
            let decoded_blob = if !req.state_blob.is_empty() {
                let blob = match postcard::from_bytes::<
                    aqueduct_gpu::Tier2PipelineStateBlob,
                >(&req.state_blob)
                {
                    Ok(b) => b,
                    Err(e) => {
                        self.send_validation_err(
                            OP_GPU_PIPELINE_CREATE,
                            Some(req.pipeline_id),
                            &format!("invalid graphics state_blob: {e}"),
                        )?;
                        return Ok(());
                    }
                };
                if let Err(diag) = blob.vertex_input.validate() {
                    self.send_validation_err(
                        OP_GPU_PIPELINE_CREATE,
                        Some(req.pipeline_id),
                        &format!("vertex_input invalid: {diag}"),
                    )?;
                    return Ok(());
                }
                Some(blob)
            } else {
                None
            };

            self.table.insert_pipeline(req.pipeline_id, PipelineRecord {
                shaders: req.shaders.clone(),
            });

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

            let vs_spirv = req.shaders.first().copied()
                .and_then(|sid| self.table.get_shader(sid))
                .map(|r| r.spirv.clone()).unwrap_or_default();
            let fs_spirv = req.shaders.get(1).copied()
                .and_then(|sid| self.table.get_shader(sid))
                .map(|r| r.spirv.clone()).unwrap_or_default();
            if !vs_spirv.is_empty() && !fs_spirv.is_empty() {
                self.backend.pipeline_created(req.pipeline_id, &vs_spirv, &fs_spirv);
            }

            if let Some(blob) = decoded_blob {
                self.backend.bind_pipeline_layout(
                    req.pipeline_id, blob.vertex_input);
                self.backend.bind_pipeline_raster_state(
                    req.pipeline_id, blob.depth, blob.blend,
                    &blob.blend_extra,
                    blob.raster, blob.topology, blob.stencil,
                    blob.primitive_restart_enable);
                self.backend.bind_pipeline_fs_implicit_lod(
                    req.pipeline_id, blob.fs_uses_implicit_lod);
                self.backend.bind_pipeline_sample_count(
                    req.pipeline_id, blob.sample_count);
                self.backend.bind_pipeline_fs_derivatives(
                    req.pipeline_id, blob.fs_uses_derivatives);
                self.backend.bind_pipeline_fs_writes_depth(
                    req.pipeline_id, blob.fs_writes_depth);
            }
        } else if matches!(req.kind, PipelineKind::Compute) {
            let cs_state = if req.state_blob.is_empty() {
                aqueduct_gpu::Tier2ComputeStateBlob::default()
            } else {
                match postcard::from_bytes::<
                    aqueduct_gpu::Tier2ComputeStateBlob,
                >(&req.state_blob)
                {
                    Ok(s) => s,
                    Err(e) => {
                        self.send_validation_err(
                            OP_GPU_PIPELINE_CREATE,
                            Some(req.pipeline_id),
                            &format!("invalid compute state_blob: {e}"),
                        )?;
                        return Ok(());
                    }
                }
            };
            self.table.insert_pipeline(req.pipeline_id, PipelineRecord {
                shaders: req.shaders.clone(),
            });
            if let Some(cs_sid) = req.shaders.first().copied() {
                if let Some(rec) = self.table.get_shader(cs_sid) {
                    if let Some(tier2) = rec.tier2_id {
                        let effective_tier2 = if cs_state.spec_overrides.is_empty() {
                            tier2
                        } else if let Some(registry) = &self.tier2_registry {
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
        } else {
            self.table.insert_pipeline(req.pipeline_id, PipelineRecord {
                shaders: req.shaders.clone(),
            });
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
        if let Err(why) = validate_frame_caps(self.backend.caps(), &req.command_buf) {
            self.send_validation_err(OP_GPU_SUBMIT_FRAME, Some(req.fence_id), &why)?;
            return Ok(());
        }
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
        let token = if self.table.get_image(req.image_id).is_none() {
            self.send_validation_err(
                OP_GPU_SHARE_SURFACE,
                Some(req.image_id),
                "image not created on this session",
            )?;
            [0u8; 32]
        } else {
            match self.backend.share_surface_token(req.image_id, &req.purpose) {
                Ok(t) => t,
                Err(diag) => {
                    self.send_validation_err(OP_GPU_SHARE_SURFACE, Some(req.image_id), &diag)?;
                    [0u8; 32]
                }
            }
        };
        let resp = ShareSurfaceResponse { share_token: token };
        log::info!("share_surface image={} purpose={:?}",
                   req.image_id, req.purpose);
        self.send_response(OP_GPU_SHARE_SURFACE, &resp)
    }

    fn handle_buffer_device_address(&mut self, m: Message) -> Result<()> {
        let req: BufferDeviceAddressPayload = postcard::from_bytes(&m.payload)?;
        let address = if self.table.get_buffer(req.buffer_id).is_none() {
            self.send_validation_err(
                OP_GPU_BUFFER_DEVICE_ADDRESS,
                Some(req.buffer_id),
                "buffer not created on this session",
            )?;
            0
        } else {
            match self.backend.buffer_device_address(req.buffer_id) {
                Ok(va) => va,
                Err(diag) => {
                    self.send_validation_err(
                        OP_GPU_BUFFER_DEVICE_ADDRESS,
                        Some(req.buffer_id),
                        &diag,
                    )?;
                    0
                }
            }
        };
        self.send_response(
            OP_GPU_BUFFER_DEVICE_ADDRESS,
            &BufferDeviceAddressResponse { address },
        )
    }

    fn handle_as_build_sizes(&mut self, m: Message) -> Result<()> {
        let req: AsBuildSizesPayload = postcard::from_bytes(&m.payload)?;
        let resp = if req.geometries.len() > aqueduct_gpu::frame::MAX_AS_BUILD_GEOMETRIES {
            self.send_validation_err(
                OP_GPU_AS_BUILD_SIZES,
                None,
                "acceleration structure geometry count exceeds maximum",
            )?;
            AsBuildSizesResponse {
                acceleration_structure_size: 0,
                update_scratch_size: 0,
                build_scratch_size: 0,
            }
        } else {
            match self.backend.as_build_sizes(&req) {
                Ok(r) => r,
                Err(diag) => {
                    self.send_validation_err(OP_GPU_AS_BUILD_SIZES, None, &diag)?;
                    AsBuildSizesResponse {
                        acceleration_structure_size: 0,
                        update_scratch_size: 0,
                        build_scratch_size: 0,
                    }
                }
            }
        };
        self.send_response(OP_GPU_AS_BUILD_SIZES, &resp)
    }

    fn handle_as_create(&mut self, m: Message) -> Result<()> {
        let req: AsCreatePayload = postcard::from_bytes(&m.payload)?;
        let checked = self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0;
        let validation = (|| -> Result<(), String> {
            ResourceTable::validate_namespace(req.as_id).map_err(|e| e.to_string())?;
            if checked && self.table.live_count() >= MAX_CHECKED_RESOURCES {
                return Err("native session resource quota".into());
            }
            if self.table.get_as(req.as_id).is_some() {
                return Err("acceleration structure already exists".into());
            }
            let buf = self
                .table
                .get_buffer(req.buffer_id)
                .ok_or_else(|| "acceleration structure backing buffer not in session".to_string())?;
            let Some(end) = req.offset.checked_add(req.size).filter(|&e| e <= buf.size) else {
                return Err("acceleration structure range exceeds backing buffer".into());
            };
            if req.size == 0 {
                return Err("acceleration structure range exceeds backing buffer".into());
            }
            if self.table.as_overlaps(req.buffer_id, req.offset, end) {
                return Err("acceleration structure range overlaps existing acceleration structure".into());
            }
            Ok(())
        })();
        let device_address = match validation {
            Err(diag) => {
                self.send_validation_err(OP_GPU_AS_CREATE, Some(req.as_id), &diag)?;
                0
            }
            Ok(()) => match self.backend.as_create(&req) {
                Ok(va) => {
                    self.table.insert_as(
                        req.as_id,
                        AsRecord {
                            buffer_id: req.buffer_id,
                            offset: req.offset,
                            size: req.size,
                        },
                    );
                    va
                }
                Err(diag) => {
                    self.send_validation_err(OP_GPU_AS_CREATE, Some(req.as_id), &diag)?;
                    0
                }
            },
        };
        self.send_response(
            OP_GPU_AS_CREATE,
            &AsCreateResponse {
                as_id: req.as_id,
                device_address,
            },
        )
    }

    fn handle_as_destroy(&mut self, m: Message) -> Result<()> {
        let req: AsDestroyPayload = postcard::from_bytes(&m.payload)?;
        if self.table.remove_as(req.as_id) {
            self.backend.as_destroyed(req.as_id);
        }
        Ok(())
    }

    fn handle_rt_pipeline_create(&mut self, m: Message) -> Result<()> {
        const MAX_RT_STAGES: usize = 256;
        const MAX_RT_GROUPS: usize = 256;
        let req: RtPipelineCreatePayload = postcard::from_bytes(&m.payload)?;
        let checked = self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0;
        let result = (|| -> Result<(), String> {
            ResourceTable::validate_namespace(req.pipeline_id).map_err(|e| e.to_string())?;
            if checked && self.table.live_count() >= MAX_CHECKED_RESOURCES {
                return Err("native session resource quota".into());
            }
            if self.table.get_pipeline(req.pipeline_id).is_some() {
                return Err("pipeline already exists".into());
            }
            if req.stages.len() > MAX_RT_STAGES || req.groups.len() > MAX_RT_GROUPS {
                return Err("ray-tracing pipeline stage/group count exceeds limit".into());
            }
            let mut spirvs = Vec::with_capacity(req.stages.len());
            let mut shader_ids = Vec::with_capacity(req.stages.len());
            for stage in &req.stages {
                let rec = self
                    .table
                    .get_shader(stage.shader_id)
                    .filter(|s| !s.spirv.is_empty())
                    .ok_or_else(|| "ray-tracing stage shader not uploaded in session".to_string())?;
                spirvs.push(rec.spirv.clone());
                shader_ids.push(stage.shader_id);
            }
            self.backend.rt_pipeline_create(&req, &spirvs)?;
            self.table
                .insert_pipeline(req.pipeline_id, PipelineRecord { shaders: shader_ids });
            Ok(())
        })();
        let resp = match result {
            Ok(()) => RtPipelineCreateResponse {
                pipeline_id: req.pipeline_id,
                ok: true,
                diagnostic: None,
            },
            Err(diag) => {
                log::warn!("rt_pipeline_create failed for {:?}: {}", req.pipeline_id, diag);
                RtPipelineCreateResponse {
                    pipeline_id: req.pipeline_id,
                    ok: false,
                    diagnostic: Some(diag),
                }
            }
        };
        self.send_response(OP_GPU_RT_PIPELINE_CREATE, &resp)
    }

    fn handle_rt_shader_group_handles(&mut self, m: Message) -> Result<()> {
        const MAX_RT_GROUPS: u32 = 256;
        let req: RtShaderGroupHandlesPayload = postcard::from_bytes(&m.payload)?;
        let resp = if req.group_count > MAX_RT_GROUPS {
            RtShaderGroupHandlesResponse {
                handles: Vec::new(),
                handle_size: 0,
                diagnostic: Some("group_count exceeds maximum".into()),
            }
        } else if self.table.get_pipeline(req.pipeline_id).is_none() {
            RtShaderGroupHandlesResponse {
                handles: Vec::new(),
                handle_size: 0,
                diagnostic: Some("ray-tracing pipeline not created on this session".into()),
            }
        } else {
            match self.backend.rt_shader_group_handles(
                req.pipeline_id,
                req.first_group,
                req.group_count,
            ) {
                Ok((handles, handle_size)) => RtShaderGroupHandlesResponse {
                    handles,
                    handle_size,
                    diagnostic: None,
                },
                Err(diag) => RtShaderGroupHandlesResponse {
                    handles: Vec::new(),
                    handle_size: 0,
                    diagnostic: Some(diag),
                },
            }
        };
        self.send_response(OP_GPU_RT_SHADER_GROUP_HANDLES, &resp)
    }

    fn validate_and_create_query_pool(&mut self, req: &QueryPoolCreatePayload) -> Result<(), String> {
        ResourceTable::validate_namespace(req.pool_id).map_err(str::to_string)?;
        if self.table.get_query_pool(req.pool_id).is_some() {
            return Err("query pool already exists".into());
        }
        if req.query_count == 0 || req.query_count > MAX_QUERY_POOL_COUNT {
            return Err(format!(
                "query_count {} out of range 1..={MAX_QUERY_POOL_COUNT}",
                req.query_count
            ));
        }
        if self.table.query_pool_count() >= MAX_QUERY_POOLS_PER_SESSION {
            return Err("session query pool quota exceeded".into());
        }
        if self
            .table
            .total_query_count()
            .saturating_add(u64::from(req.query_count))
            > MAX_QUERIES_PER_SESSION
        {
            return Err("session total query count quota exceeded".into());
        }
        if self.backend.caps() & HandshakeResponse::CAPS_CHECKED_COMPUTE != 0
            && self.table.live_count() >= MAX_CHECKED_RESOURCES
        {
            return Err("native session resource quota".into());
        }
        self.backend
            .create_query_pool(req.pool_id, req.query_type, req.query_count)?;
        self.table.insert_query_pool(
            req.pool_id,
            QueryPoolRecord {
                query_type: req.query_type,
                query_count: req.query_count,
            },
        );
        Ok(())
    }

    fn validate_and_reset_query_pool(&self, req: &QueryPoolResetPayload) -> Result<(), String> {
        let pool = self
            .table
            .get_query_pool(req.pool_id)
            .ok_or_else(|| "query pool not created on this session".to_string())?;
        if req
            .first_query
            .checked_add(req.query_count)
            .is_none_or(|end| end > pool.query_count)
        {
            return Err(format!(
                "query reset range {}..+{:?} exceeds pool count {}",
                req.first_query, req.query_count, pool.query_count
            ));
        }
        self.backend
            .reset_query_pool(req.pool_id, req.first_query, req.query_count)
    }

    fn handle_query_pool_create(&mut self, m: Message) -> Result<()> {
        let req: QueryPoolCreatePayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = self.validate_and_create_query_pool(&req) {
            self.send_validation_err(OP_GPU_QUERY_POOL_CREATE, Some(req.pool_id), &why)?;
        }
        Ok(())
    }

    fn handle_query_pool_destroy(&mut self, m: Message) -> Result<()> {
        let req: QueryPoolDestroyPayload = postcard::from_bytes(&m.payload)?;
        if self.table.remove_query_pool(req.pool_id) {
            self.backend.destroy_query_pool(req.pool_id);
        }
        Ok(())
    }

    fn handle_query_pool_reset(&mut self, m: Message) -> Result<()> {
        let req: QueryPoolResetPayload = postcard::from_bytes(&m.payload)?;
        if let Err(why) = self.validate_and_reset_query_pool(&req) {
            self.send_validation_err(OP_GPU_QUERY_POOL_RESET, Some(req.pool_id), &why)?;
        }
        Ok(())
    }

    fn handle_query_pool_results(&mut self, m: Message) -> Result<()> {
        let req: QueryPoolResultsPayload = postcard::from_bytes(&m.payload)?;
        let resp = match self.table.get_query_pool(req.pool_id) {
            None => {
                self.send_validation_err(
                    OP_GPU_QUERY_POOL_RESULTS,
                    Some(req.pool_id),
                    "query pool not created on this session",
                )?;
                QueryPoolResultsResponse {
                    ready: false,
                    values: Vec::new(),
                    availability: Vec::new(),
                }
            }
            Some(pool)
                if req
                    .first_query
                    .checked_add(req.query_count)
                    .is_none_or(|end| end > pool.query_count) =>
            {
                self.send_validation_err(
                    OP_GPU_QUERY_POOL_RESULTS,
                    Some(req.pool_id),
                    "query results range exceeds pool query_count",
                )?;
                QueryPoolResultsResponse {
                    ready: false,
                    values: Vec::new(),
                    availability: Vec::new(),
                }
            }
            Some(_) => match self.backend.get_query_pool_results(
                req.pool_id,
                req.first_query,
                req.query_count,
                req.flags,
            ) {
                Ok(r) => r,
                Err(diag) => {
                    self.send_validation_err(
                        OP_GPU_QUERY_POOL_RESULTS,
                        Some(req.pool_id),
                        &diag,
                    )?;
                    QueryPoolResultsResponse {
                        ready: false,
                        values: Vec::new(),
                        availability: Vec::new(),
                    }
                }
            },
        };
        self.send_response(OP_GPU_QUERY_POOL_RESULTS, &resp)
    }

    /// `OP_GPU_PRESENT` — forward to the backend's `present` hook.
    /// Backends route to their actual surface→window map (today
    /// just bumps a counter; frescod-aqueduct's installed
    /// backend can override to drive its per-window WindowSurface).
    fn handle_present(&mut self, m: Message) -> Result<()> {
        let req: PresentPayload = postcard::from_bytes(&m.payload)?;
        if self.table.get_image(req.image_id).is_none() {
            self.send_validation_err(
                OP_GPU_PRESENT,
                Some(req.image_id),
                "image not created on this session",
            )?;
            return Ok(());
        }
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
        log::warn!(
            "session validation error opcode={:#x} resource_id={:?}: {}",
            opcode,
            resource_id,
            diagnostic
        );
        self.send_event(OP_GPU_VALIDATION_ERR, &ValidationErrEvent {
            opcode,
            resource_id,
            diagnostic: diagnostic.to_string(),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Workaround for unused-field lint on `FenceRecord` (re-export so
/// the symbol is referenced).
#[allow(dead_code)]
pub(crate) const _PIN_FENCE_RECORD: Option<FenceRecord> = None;

#[cfg(test)]
mod tests {
    #[test]
    fn sampler_lod_ranges_clamp_infinities_and_refuse_nan() {
        assert!(sampler_lod_range_ok(0.0, f32::INFINITY));
        assert!(sampler_lod_range_ok(f32::NEG_INFINITY, 0.0));
        assert!(sampler_lod_range_ok(f32::NEG_INFINITY, f32::INFINITY));
        assert_eq!(clamp_sampler_lod(f32::INFINITY), 1000.0);
        assert_eq!(clamp_sampler_lod(f32::NEG_INFINITY), 0.0);
        for (lo, hi) in [(f32::NAN, 1.0), (0.0, f32::NAN), (2.0, 1.0), (f32::INFINITY, 0.0)] {
            assert!(!sampler_lod_range_ok(lo, hi), "[{lo}, {hi}]");
        }
    }

    use super::*;
    use crate::StubBackend;
    use std::os::unix::net::UnixStream;
    use std::thread;

    #[test]
    fn shader_upload_rejects_id_collision_on_non_checked_backend() {
        let backend = Arc::new(StubBackend::new());
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend.clone());
        let join = thread::spawn(move || s.run());

        let mut conn = Connection::wrap(app).unwrap();
        let hs = HandshakePayload {
            protocol_version: 1,
            client_kind: ClientKind::FrescodRenderer,
        };
        conn.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
        let _ = conn.recv_message().unwrap();

        let h1 = [0x12u8; 32];
        let mut h2 = [0x12u8; 32];
        h2[31] = 0x99; // same top 28 bits, different hash!

        let u1 = ShaderUploadPayload {
            bytecode_hash: h1,
            kind: ShaderKind::Nir,
            backend: backend.identity(),
            bytecode: vec![1, 2, 3, 4],
        };
        conn.send_message(CLASS_GPU, OP_GPU_SHADER_UPLOAD, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&u1).unwrap()).unwrap();
        let r1: ShaderUploadResponse = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(r1.shader_id.is_some());

        let u2 = ShaderUploadPayload {
            bytecode_hash: h2,
            kind: ShaderKind::Nir,
            backend: backend.identity(),
            bytecode: vec![5, 6, 7, 8],
        };
        conn.send_message(CLASS_GPU, OP_GPU_SHADER_UPLOAD, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&u2).unwrap()).unwrap();
        let r2: ShaderUploadResponse = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(r2.shader_id.is_none());
        assert!(r2.diagnostic.contains("collision"));

        drop(conn);
        join.join().unwrap().unwrap();
    }

    use aqueduct_gpu::ids::ResourceId;

    /// Refuses the frames whose first byte is 0xEE, runs the rest.
    struct RefusingMockBackend;

    impl crate::Backend for RefusingMockBackend {
        fn identity(&self) -> aqueduct_gpu::backends::BackendId {
            aqueduct_gpu::backends::BackendId::new(aqueduct_gpu::backends::GpuVendor::Amd, 0x1036)
        }
        fn caps(&self) -> u64 {
            HandshakeResponse::CAPS_CHECKED_COMPUTE | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS
        }
        fn max_frame_bytes(&self) -> u32 {
            4096
        }
        fn max_fences_inflight(&self) -> u32 {
            32
        }
        fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
            [0; 32]
        }
        fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
            true
        }
        fn submit_frame_checked(&self, _: ResourceId, _: u64, frame: &[u8]) -> Result<bool, String> {
            if frame.first() == Some(&0xEE) {
                return Err("refused at execution".into());
            }
            Ok(true)
        }
    }

    #[test]
    fn a_refused_submit_loses_the_device_for_every_later_submit() {
        // `refuse_first`: the first submit is refused; the rest would run.
        let run = |refuse_first: bool| -> Vec<bool> {
            let (app, worker) = UnixStream::pair().unwrap();
            let s = Session::new(Connection::wrap(worker).unwrap(), Arc::new(RefusingMockBackend));
            let join = thread::spawn(move || s.run());
            let mut conn = Connection::wrap(app).unwrap();
            let hs = HandshakePayload { protocol_version: 1, client_kind: ClientKind::VulkanIcd };
            conn.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
            let _ = conn.recv_message().unwrap();
            let fence = ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, 1);
            conn.send_message(CLASS_GPU, OP_GPU_FENCE_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&FenceCreatePayload { fence_id: fence }).unwrap()).unwrap();
            let r: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
            r.unwrap();
            let mut out = Vec::new();
            for t in 1..=3u64 {
                let frame = if refuse_first && t == 1 { vec![0xEE] } else { vec![0x00] };
                let p = SubmitFramePayload { fence_id: fence, timeline: t, command_buf: frame };
                conn.send_message(CLASS_GPU, OP_GPU_SUBMIT_FRAME, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&p).unwrap()).unwrap();
                let r: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
                out.push(r.is_ok());
            }
            drop(conn);
            join.join().unwrap().unwrap();
            out
        };
        assert_eq!(run(false), vec![true, true, true], "the control: every submit runs");
        assert_eq!(run(true), vec![false, false, false], "after a refusal no submit runs");
    }

    #[derive(Default)]
    struct FullGfxMockState {
        destroyed_views: std::sync::Mutex<Vec<ResourceId>>,
        buffer_usages: std::sync::Mutex<Vec<(ResourceId, u64, u8)>>,
    }

    struct FullGfxMockBackend {
        state: Arc<FullGfxMockState>,
    }

    impl crate::Backend for FullGfxMockBackend {
        fn identity(&self) -> aqueduct_gpu::backends::BackendId {
            aqueduct_gpu::backends::BackendId::new(aqueduct_gpu::backends::GpuVendor::Amd, 0x1201)
        }
        fn caps(&self) -> u64 {
            HandshakeResponse::CAPS_CHECKED_COMPUTE
                | HandshakeResponse::CAPS_CHECKED_GRAPHICS
                | HandshakeResponse::CAPS_FULL_GRAPHICS
        }
        fn max_frame_bytes(&self) -> u32 {
            4 * 1024 * 1024
        }
        fn max_fences_inflight(&self) -> u32 {
            32
        }
        fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
            [0xAA; 32]
        }
        fn image_create_full(&self, _id: ResourceId, _req: &ImageCreatePayload) -> Result<(), String> {
            Ok(())
        }
        fn image_view_create(&self, _req: &ImageViewCreatePayload) -> Result<(), String> {
            Ok(())
        }
        fn image_view_destroyed(&self, view_id: ResourceId) {
            self.state.destroyed_views.lock().unwrap().push(view_id);
        }
        fn buffer_create_checked_with_usage(
            &self,
            id: ResourceId,
            size: u64,
            memory_usage: u8,
        ) -> Result<(), String> {
            self.state.buffer_usages.lock().unwrap().push((id, size, memory_usage));
            Ok(())
        }
        fn submit_frame(&self, _fence_id: ResourceId, _timeline: u64, _frame_buf: &[u8]) -> bool {
            true
        }
        fn memory_region_map_fd(&self, _region: ResourceId) -> Result<Option<(std::os::fd::OwnedFd, u64)>, String> {
            // Any fd stands in for a BO's map fd here.
            let (a, _b) = UnixStream::pair().map_err(|e| e.to_string())?;
            Ok(Some((a.into(), 1 << 20)))
        }
    }

    #[test]
    fn a_map_fd_goes_once_per_memory_and_no_image_binds_that_memory_after() {
        let state = Arc::new(FullGfxMockState::default());
        let backend = Arc::new(FullGfxMockBackend { state });
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend);
        let join = thread::spawn(move || s.run());
        let mut conn = Connection::wrap(app).unwrap();
        let hs = HandshakePayload { protocol_version: 1, client_kind: ClientKind::VulkanIcd };
        conn.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
        let _ = conn.recv_message().unwrap();
        let id = |n: u32| ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, n);
        let mut create = |conn: &mut Connection, region: ResourceId, usage: MemoryUsage| {
            let req = MemoryCreatePayload { region_id: region, size: 65536, usage };
            conn.send_message(CLASS_GPU, OP_GPU_MEMORY_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&req).unwrap()).unwrap();
            let r: Result<MemoryCreateResponse, String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
            assert!(r.is_ok());
        };
        let map_fd = |conn: &mut Connection, region: ResourceId| -> Result<MemoryMapFdResponse, String> {
            let req = MemoryMapFdPayload { region_id: region };
            conn.send_message(CLASS_GPU, OP_GPU_MEMORY_MAP_FD, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&req).unwrap()).unwrap();
            postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap()
        };
        let image_in = |conn: &mut Connection, image: ResourceId, region: ResourceId| -> Result<(), String> {
            let req = ImageCreatePayload {
                image_id: image, backing_region: region, region_offset: 0, format: 37,
                width: 16, height: 16, depth: 1, mip_levels: 1, array_layers: 1, usage: 0x04, samples: 1,
            };
            conn.send_message(CLASS_GPU, OP_GPU_IMAGE_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&req).unwrap()).unwrap();
            postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap()
        };

        create(&mut conn, id(1), MemoryUsage::Staging);
        let first = map_fd(&mut conn, id(1)).expect("a map fd for host-visible memory");
        assert_eq!((first.region_id, first.size), (id(1), 1 << 20));
        assert_eq!(conn.take_fds(1).map(|v| v.len()), Some(1), "the fd came with the answer");
        assert!(map_fd(&mut conn, id(1)).is_err(), "a second map fd for one memory");
        assert!(conn.take_fds(1).is_none(), "a refusal carries no fd");
        assert!(image_in(&mut conn, id(2), id(1)).is_err(), "an image bound memory the client maps");
        assert!(map_fd(&mut conn, id(9)).is_err(), "a map fd for memory not in the session");

        create(&mut conn, id(3), MemoryUsage::Staging);
        assert!(image_in(&mut conn, id(4), id(3)).is_ok());
        assert!(map_fd(&mut conn, id(3)).is_err(), "a map fd for memory that holds an image");

        drop(conn);
        join.join().unwrap().ok();
    }

    #[test]
    fn full_graphics_image_quota_enforces_256b_aligned_mips_and_min_alloc() {
        let state = Arc::new(FullGfxMockState::default());
        let backend = Arc::new(FullGfxMockBackend { state });
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend);
        let join = thread::spawn(move || s.run());

        let mut conn = Connection::wrap(app).unwrap();
        let hs = HandshakePayload {
            protocol_version: 1,
            client_kind: ClientKind::VulkanIcd,
        };
        conn.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
        let _ = conn.recv_message().unwrap();

        let id = |n: u32| ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, n);

        // 1) Allocate a ~5.3 MiB memory region (what unaligned mip math used to accept for 1x4096x13mips x 64 layers)
        let mem_small_mips = id(1);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_small_mips,
                size: 5_600_000,
                usage: MemoryUsage::ImageBacking,
            }).unwrap(),
        ).unwrap();
        let _: Result<MemoryCreateResponse, String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();

        let img_mip_req = ImageCreatePayload {
            image_id: id(2),
            backing_region: mem_small_mips,
            region_offset: 0,
            format: 37, // VK_FORMAT_R8G8B8A8_UNORM
            width: 1,
            height: 4096,
            depth: 1,
            mip_levels: 13,
            array_layers: 64,
            usage: 0x04,
            samples: 1,
        };
        conn.send_message(CLASS_GPU, OP_GPU_IMAGE_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&img_mip_req).unwrap()).unwrap();
        let res: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(res.is_err(), "256B-aligned mip footprint (~128 MiB) must fail 5.6 MiB backing memory");

        // 2) 1x1 RGBA8 image must enforce the 64x64 (16 KiB) min_alloc floor
        let mem_tiny = id(3);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_tiny,
                size: 4096,
                usage: MemoryUsage::ImageBacking,
            }).unwrap(),
        ).unwrap();
        let _: Result<MemoryCreateResponse, String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();

        let img_1x1_req = ImageCreatePayload {
            image_id: id(4),
            backing_region: mem_tiny,
            region_offset: 0,
            format: 37,
            width: 1,
            height: 1,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x10,
            samples: 1,
        };
        conn.send_message(CLASS_GPU, OP_GPU_IMAGE_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&img_1x1_req).unwrap()).unwrap();
        let res_1x1: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(res_1x1.is_err(), "1x1 RGBA8 image must require 16 KiB min_alloc floor");

        // 3) 16 KiB memory succeeds for 1x1 RGBA8
        let mem_16k = id(5);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_16k,
                size: 16384,
                usage: MemoryUsage::ImageBacking,
            }).unwrap(),
        ).unwrap();
        let _: Result<MemoryCreateResponse, String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        let img_1x1_ok = ImageCreatePayload { backing_region: mem_16k, ..img_1x1_req };
        conn.send_message(CLASS_GPU, OP_GPU_IMAGE_CREATE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&img_1x1_ok).unwrap()).unwrap();
        let res_ok: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(res_ok.is_ok(), "16 KiB backing memory should succeed for 1x1 RGBA8: {res_ok:?}");

        drop(conn);
        join.join().unwrap().unwrap();
    }

    #[test]
    fn image_destroy_purges_child_views_and_unchecked_view_create_validates() {
        let state = Arc::new(FullGfxMockState::default());
        let backend = Arc::new(FullGfxMockBackend { state: state.clone() });
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend);
        let join = thread::spawn(move || s.run());

        let mut conn = Connection::wrap(app).unwrap();
        let hs = HandshakePayload {
            protocol_version: 1,
            client_kind: ClientKind::VulkanIcd,
        };
        conn.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
        let _ = conn.recv_message().unwrap();

        let id = |n: u32| ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, n);

        // Create backing memory (16 KiB * 6 layers = 98304) and 6-layer image
        let mem_id = id(10);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_id,
                size: 128 * 1024,
                usage: MemoryUsage::ImageBacking,
            }).unwrap(),
        ).unwrap();
        let _: Result<MemoryCreateResponse, String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();

        let img_id = id(11);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&ImageCreatePayload {
                image_id: img_id,
                backing_region: mem_id,
                region_offset: 0,
                format: 37,
                width: 64,
                height: 64,
                depth: 1,
                mip_levels: 1,
                array_layers: 6,
                usage: 0x04,
                samples: 1,
            }).unwrap(),
        ).unwrap();
        let img_res: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(img_res.is_ok());

        // Create two views on img_id
        let view1 = id(12);
        let view2 = id(13);
        for (vid, vtype, layers) in [
            (view1, WireImageViewType::Tex2D, 1),
            (view2, WireImageViewType::Cube, 6),
        ] {
            conn.send_message(
                CLASS_GPU,
                OP_GPU_IMAGE_VIEW_CREATE,
                flag::RESPONSE_EXPECTED,
                &postcard::to_stdvec(&ImageViewCreatePayload {
                    view_id: vid,
                    image_id: img_id,
                    view_type: vtype,
                    format: 37,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: layers,
                    components: [0; 4],
                    aspect_mask: 1,
                }).unwrap(),
            ).unwrap();
            let vres: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
            assert!(vres.is_ok());
        }

        // Destroy the parent image; both child views must be purged from backend
        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_DESTROY,
            0,
            &postcard::to_stdvec(&ImageDestroyPayload { image_id: img_id }).unwrap(),
        ).unwrap();

        // Sync via OP_GPU_FENCE_CREATE so destroy has been processed
        conn.send_message(
            CLASS_GPU,
            OP_GPU_FENCE_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&FenceCreatePayload { fence_id: id(14) }).unwrap(),
        ).unwrap();
        let _: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();

        {
            let destroyed = state.destroyed_views.lock().unwrap();
            assert!(destroyed.contains(&view1), "child view1 should be purged on image destroy");
            assert!(destroyed.contains(&view2), "child view2 should be purged on image destroy");
        }

        // Re-create image and confirm view1 ID is no longer considered duplicate
        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&ImageCreatePayload {
                image_id: img_id,
                backing_region: mem_id,
                region_offset: 0,
                format: 37,
                width: 64,
                height: 64,
                depth: 1,
                mip_levels: 1,
                array_layers: 6,
                usage: 0x04,
                samples: 1,
            }).unwrap(),
        ).unwrap();
        let img_res2: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(img_res2.is_ok());

        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_VIEW_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&ImageViewCreatePayload {
                view_id: view1,
                image_id: img_id,
                view_type: WireImageViewType::Tex2D,
                format: 37,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
                components: [0; 4],
                aspect_mask: 1,
            }).unwrap(),
        ).unwrap();
        let reuse_res: Result<(), String> = postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(reuse_res.is_ok(), "purged view1 ID must be reusable after parent image destroy");

        drop(conn);
        join.join().unwrap().unwrap();

        // Also test non-checked StubBackend path rejects duplicate view_id and invalid Cube layer_count
        let stub = Arc::new(StubBackend::new());
        let (app2, worker2) = UnixStream::pair().unwrap();
        let s2 = Session::new(Connection::wrap(worker2).unwrap(), stub);
        let join2 = thread::spawn(move || s2.run());
        let mut c2 = Connection::wrap(app2).unwrap();
        c2.send_message(CLASS_GPU, OP_GPU_HANDSHAKE, flag::RESPONSE_EXPECTED, &postcard::to_stdvec(&hs).unwrap()).unwrap();
        let _ = c2.recv_message().unwrap();

        c2.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_CREATE,
            0,
            &postcard::to_stdvec(&ImageCreatePayload {
                image_id: id(20),
                backing_region: id(0),
                region_offset: 0,
                format: 37,
                width: 64,
                height: 64,
                depth: 1,
                mip_levels: 1,
                array_layers: 6,
                usage: 0x04,
                samples: 1,
            }).unwrap(),
        ).unwrap();
        // Invalid Cube with 3 layers -> validation error event
        c2.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_VIEW_CREATE,
            0,
            &postcard::to_stdvec(&ImageViewCreatePayload {
                view_id: id(21),
                image_id: id(20),
                view_type: WireImageViewType::Cube,
                format: 37,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 3,
                components: [0; 4],
                aspect_mask: 1,
            }).unwrap(),
        ).unwrap();
        let ev1: ValidationErrEvent = postcard::from_bytes(&c2.recv_message().unwrap().payload).unwrap();
        assert!(ev1.diagnostic.contains("Cube"));

        // Valid view id(21), then duplicate view id(21) -> validation error event
        let valid_view = ImageViewCreatePayload {
            view_id: id(21),
            image_id: id(20),
            view_type: WireImageViewType::Tex2D,
            format: 37,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
            components: [0; 4],
            aspect_mask: 1,
        };
        c2.send_message(CLASS_GPU, OP_GPU_IMAGE_VIEW_CREATE, 0, &postcard::to_stdvec(&valid_view).unwrap()).unwrap();
        c2.send_message(CLASS_GPU, OP_GPU_IMAGE_VIEW_CREATE, 0, &postcard::to_stdvec(&valid_view).unwrap()).unwrap();
        let ev2: ValidationErrEvent = postcard::from_bytes(&c2.recv_message().unwrap().payload).unwrap();
        assert!(ev2.diagnostic.contains("already exists"));

        drop(c2);
        join2.join().unwrap().unwrap();
    }

    #[test]
    fn wave9_event_and_view_index_require_caps_multiview_subpass() {
        use aqueduct_gpu::frame::{FrameBuilder, ResetEventCmd, SetEventCmd, WaitEventsCmd};
        for op_name in ["SetViewIndex", "SetEvent", "ResetEvent", "WaitEvents"] {
            let mut fb = FrameBuilder::new(4096);
            match op_name {
                "SetViewIndex" => fb.push_set_view_index(1).unwrap(),
                "SetEvent" => fb
                    .push_set_event(SetEventCmd {
                        event_id: 1,
                        stage_mask: 1,
                    })
                    .unwrap(),
                "ResetEvent" => fb
                    .push_reset_event(ResetEventCmd {
                        event_id: 1,
                        stage_mask: 1,
                    })
                    .unwrap(),
                "WaitEvents" => fb
                    .push_wait_events(&WaitEventsCmd {
                        src_stage_mask: 1,
                        dst_stage_mask: 1,
                        event_ids: vec![1],
                    })
                    .unwrap(),
                _ => unreachable!(),
            }
            let err = super::validate_frame_caps(
                HandshakeResponse::CAPS_CHECKED_COMPUTE | HandshakeResponse::CAPS_FULL_GRAPHICS,
                fb.as_bytes(),
            )
            .expect_err("must reject multiview/event ops without CAPS_MULTIVIEW_SUBPASS");
            assert!(err.contains("CAPS_MULTIVIEW_SUBPASS"), "{op_name}: {err}");
            assert!(super::validate_frame_caps(
                HandshakeResponse::CAPS_MULTIVIEW_SUBPASS,
                fb.as_bytes()
            )
            .is_ok());
        }
    }

    #[test]
    fn checked_buffer_create_forwards_backing_memory_usage_hint() {
        let state = Arc::new(FullGfxMockState::default());
        let backend = Arc::new(FullGfxMockBackend {
            state: Arc::clone(&state),
        });
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend);
        let join = thread::spawn(move || s.run());

        let mut conn = Connection::wrap(app).unwrap();
        conn.send_message(
            CLASS_GPU,
            OP_GPU_HANDSHAKE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&HandshakePayload {
                protocol_version: 1,
                client_kind: ClientKind::VulkanIcd,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        let id = |n: u32| ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, n);

        // Staging memory region -> Staging buffer hint.
        let mem_gtt = id(10);
        let buf_gtt = id(11);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_gtt,
                size: 4096,
                usage: MemoryUsage::Staging,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();
        conn.send_message(
            CLASS_GPU,
            OP_GPU_BUFFER_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&BufferCreatePayload {
                buffer_id: buf_gtt,
                backing_region: mem_gtt,
                region_offset: 0,
                size: 1024,
                usage: 1,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        // BufferBacking memory region -> VRAM BufferBacking hint.
        let mem_vram = id(12);
        let buf_vram = id(13);
        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem_vram,
                size: 4096,
                usage: MemoryUsage::BufferBacking,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();
        conn.send_message(
            CLASS_GPU,
            OP_GPU_BUFFER_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&BufferCreatePayload {
                buffer_id: buf_vram,
                backing_region: mem_vram,
                region_offset: 0,
                size: 2048,
                usage: 0x80,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        drop(conn);
        join.join().unwrap().unwrap();

        let seen = state.buffer_usages.lock().unwrap();
        assert_eq!(
            *seen,
            vec![
                (buf_gtt, 1024, MemoryUsage::Staging as u8),
                (buf_vram, 2048, MemoryUsage::BufferBacking as u8),
            ]
        );
    }

    #[test]
    fn wave43_session_allows_buffer_aliasing_and_tex1d_views() {
        let state = Arc::new(FullGfxMockState::default());
        let backend = Arc::new(FullGfxMockBackend { state });
        let (app, worker) = UnixStream::pair().unwrap();
        let s = Session::new(Connection::wrap(worker).unwrap(), backend);
        let join = thread::spawn(move || s.run());
        let mut conn = Connection::wrap(app).unwrap();

        conn.send_message(
            CLASS_GPU,
            OP_GPU_HANDSHAKE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&HandshakePayload {
                protocol_version: 1,
                client_kind: ClientKind::VulkanIcd,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        let id = |n: u32| ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, n);
        let mem = id(10);
        let buf1 = id(11);
        let buf2 = id(12);
        let img1d = id(13);
        let img_overlap = id(14);
        let view1d = id(15);
        let view1d_arr = id(16);

        conn.send_message(
            CLASS_GPU,
            OP_GPU_MEMORY_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&MemoryCreatePayload {
                region_id: mem,
                size: 16384,
                usage: MemoryUsage::BufferBacking,
            })
            .unwrap(),
        )
        .unwrap();
        let _ = conn.recv_message().unwrap();

        for bid in [buf1, buf2] {
            conn.send_message(
                CLASS_GPU,
                OP_GPU_BUFFER_CREATE,
                flag::RESPONSE_EXPECTED,
                &postcard::to_stdvec(&BufferCreatePayload {
                    buffer_id: bid,
                    backing_region: mem,
                    region_offset: 0,
                    size: 1024,
                    usage: 0x20,
                })
                .unwrap(),
            )
            .unwrap();
            let res: Result<(), String> =
                postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
            assert!(res.is_ok(), "aliased buffer {bid:?} must succeed: {res:?}");
        }

        // Overlapping image at offset 0 still fails closed (buffer-image disjointness preserved).
        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&ImageCreatePayload {
                image_id: img_overlap,
                backing_region: mem,
                region_offset: 0,
                format: 37,
                width: 16,
                height: 16,
                depth: 1,
                mip_levels: 1,
                array_layers: 1,
                usage: 0x04,
                samples: 1,
            })
            .unwrap(),
        )
        .unwrap();
        let res_overlap: Result<(), String> =
            postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(res_overlap.is_err(), "overlapping image must fail");

        conn.send_message(
            CLASS_GPU,
            OP_GPU_IMAGE_CREATE,
            flag::RESPONSE_EXPECTED,
            &postcard::to_stdvec(&ImageCreatePayload {
                image_id: img1d,
                backing_region: mem,
                region_offset: 4096,
                format: 37,
                width: 64,
                height: 1,
                depth: 1,
                mip_levels: 1,
                array_layers: 3,
                usage: 0x04,
                samples: 1,
            })
            .unwrap(),
        )
        .unwrap();
        let res_1d: Result<(), String> =
            postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
        assert!(res_1d.is_ok(), "1D image must succeed: {res_1d:?}");

        for (vid, vt, lc) in [
            (view1d, WireImageViewType::Tex1D, 1),
            (view1d_arr, WireImageViewType::Tex1DArray, 3),
        ] {
            conn.send_message(
                CLASS_GPU,
                OP_GPU_IMAGE_VIEW_CREATE,
                flag::RESPONSE_EXPECTED,
                &postcard::to_stdvec(&ImageViewCreatePayload {
                    view_id: vid,
                    image_id: img1d,
                    view_type: vt,
                    format: 37,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: lc,
                    components: [0; 4],
                    aspect_mask: 1,
                })
                .unwrap(),
            )
            .unwrap();
            let res_v: Result<(), String> =
                postcard::from_bytes(&conn.recv_message().unwrap().payload).unwrap();
            assert!(res_v.is_ok(), "1D/1DArray view must succeed: {res_v:?}");
        }

        drop(conn);
        join.join().unwrap().unwrap();
    }
}
