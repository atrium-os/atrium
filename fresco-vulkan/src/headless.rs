//! Headless Vulkan renderer — no swapchain, no surface, no window.
//!
//! Renders into an off-screen `vk::Image` at a configurable size,
//! then copies the rendered pixels into a host-visible buffer that
//! the consumer (frescod, conformance tests, lavapipe-in-QEMU CI)
//! can read back.
//!
//! This is the **production-target** Vulkan path for Atrium:
//! - In QEMU + lavapipe, there's no display surface; we render to a
//!   buffer and dump to PNG (CI lane) or hand to frescod's
//!   atrium-gpu-rs scanout BO (production path).
//! - On real FreeBSD HW (D5+), frescod owns the display via the
//!   Atrium GPU ABI; the rendered image gets memcpy'd into the
//!   scanout BO before page-flip.
//! - On macOS dev with venus passthrough, headless still works —
//!   the guest's lavapipe or venus-host drivers don't need a WSI
//!   surface to produce pixels.
//!
//! The windowed `Renderer` (in `renderer.rs`) is kept for the
//! archived POC reference and stays useful for the macOS-host
//! dev workflow when running a Vulkan demo directly. Production
//! frescod uses this headless path exclusively.

use std::collections::HashMap;
use std::ffi::c_char;
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use ash::vk;

use crate::frame::{GlyphInstance, GlyphRunNode, OpFrameResources, PathNode, SceneNode};
use crate::pipeline::{op_kind, OpPipelines};
use crate::renderer::TextureBatch;
use crate::resource::{self, Resource, UploadRequest};

/// One glyph_run dispatch batched by atlas slot. The renderer issues
/// one compute + one draw cycle per batch; nodes within the batch all
/// reference the same atlas. Mirrors `TextureBatch`'s shape but with
/// the per-glyph-instance data carried alongside the SceneNode list.
#[derive(Clone, Debug)]
pub struct GlyphRunBatch {
    /// Atlas slot id; the per-slot descriptor set is allocated lazily
    /// (same pattern as the texture op).
    pub atlas_slot_id: u32,
    /// Scene nodes for this batch. Each node's `meta[1]` (glyph_offset)
    /// is into THIS batch's `glyphs` buffer (the renderer fixes up
    /// offsets when assembling the per-frame storage).
    pub nodes:  Vec<GlyphRunNode>,
    /// Glyph instances referenced by the nodes' meta offsets.
    pub glyphs: Vec<GlyphInstance>,
}

/// Per-run queue progress counters captured from a single
/// [`HeadlessRenderer::render_to_buffer_with_progress`] execution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderProgress {
    /// Queue submissions completed (`vkQueueSubmit` + fence wait).
    pub submissions: u32,
    /// Compute dispatches executed across active pipelines.
    pub compute_dispatches: u32,
    /// Instanced graphics draws executed across active pipelines.
    pub draw_calls: u32,
    /// Total compute work-items submitted.
    pub compute_nodes: u32,
    /// Total instances drawn across all graphics pipelines.
    pub drawn_instances: u32,
    /// Total instances emitted by the compute pipelines as read back from counters.
    pub counter_instances: u32,
}

/// Op-ids for atrium-core's bundled ops. Hardcoded for now; per the
/// spec §3.4 closed registry, these are pinned. Mirrors the constants
/// in `fresco-protocol::scene_ops::*`.
const OP_ID_RECT:            u32 = 0x1000;
const OP_ID_TEXTURE:         u32 = 0x1001;
const OP_ID_PATH:            u32 = 0x1002;
const OP_ID_TEXT_GLYPH_RUN:  u32 = 0x2000;

/// Atrium teal — the default clear color, same value as the windowed
/// `Renderer`. Recognisable so smoke-tests can confirm the render-pass
/// path is alive (vs an all-black image which could mean "render pass
/// didn't run").
///
/// Linear values that sRGB-encode to (10, 128, 140) = `#0A808C` (the
/// signature dark teal). With the `B8G8R8A8_SRGB` color attachment
/// format below the GPU applies the linear→sRGB transfer at write,
/// so what ends up in the framebuffer + PNG is `#0A808C`.
const CLEAR_COLOR: [f32; 4] = [0.00304, 0.2158, 0.2603, 1.0];

/// Pre-recorded handles + count for one op's contribution to a frame.
/// Same shape as the windowed Renderer's DrawPlan.
struct DrawPlan {
    compute_pipeline: vk::Pipeline,
    compute_layout:   vk::PipelineLayout,
    compute_set:      vk::DescriptorSet,
    render_pipeline:  vk::Pipeline,
    render_layout:    vk::PipelineLayout,
    render_set:       vk::DescriptorSet,
    counter_buf:      vk::Buffer,
    instance_buf:     vk::Buffer,
    /// Compute-dispatch input count (one work-item per scene node).
    n:                u32,
    /// Total instance count for the indirect draw. Equal to `n` for
    /// ops that expand 1 node → 1 instance (Rect, Texture, Path);
    /// for GlyphRun, equal to the total glyph count across all nodes
    /// in this batch (one node expands to N glyphs).
    draw_instances:   u32,
}

/// sRGB color attachment: Pergola colors travel the wire in linear
/// RGB (correct for blending math); the GPU applies the linear→sRGB
/// transfer when writing to this attachment, so the final framebuffer
/// holds sRGB-encoded bytes ready for direct scanout / PNG dump.
/// Display ICC profiles (per-monitor calibration) are a separate
/// later layer — see Pergola spec §8.1.
const COLOR_FORMAT: vk::Format = vk::Format::B8G8R8A8_SRGB;

/// A headless Vulkan device that renders into a single off-screen
/// color image. The image is **device-local** (fast for GPU writes);
/// pixel readback goes through a host-visible staging buffer.
///
/// Single-frame-in-flight: each `clear_and_readback` does a full
/// submit + queue-wait + buffer copy. Production rendering will use
/// the same instance/device but call into the existing render-pass
/// machinery in `renderer.rs` (extracted to shared helpers in a
/// follow-up).
pub struct HeadlessRenderer {
    /* Lifetime: dropped LIFO. */
    _entry:    ash::Entry,
    instance:  ash::Instance,

    physical_device: vk::PhysicalDevice,
    #[allow(dead_code)]
    queue_family:    u32,
    device:          ash::Device,
    queue:           vk::Queue,

    extent:          vk::Extent2D,

    /* Off-screen render target: device-local image we render into. */
    color_image:     vk::Image,
    color_memory:    vk::DeviceMemory,
    color_view:      vk::ImageView,

    /* Render-pass scaffolding so the off-screen image can be a real
     * color attachment (begin/end render pass + cmd_draw inside).
     * Same shape as `renderer.rs::create_render_pass`, minus the
     * PRESENT_SRC final layout (we transition to TRANSFER_SRC manually
     * before the readback copy). */
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,

    /* Host-visible staging buffer for readback. */
    readback_buffer: vk::Buffer,
    readback_memory: vk::DeviceMemory,
    readback_size:   vk::DeviceSize,

    cmd_pool:   vk::CommandPool,
    /// "Current frame" handles — assigned at the start of each
    /// `render_to_buffer` call from `cmd_buffers[frame_idx]` /
    /// `fences[frame_idx]`. All existing recording/submit/wait code
    /// keeps using `self.cmd_buffer` / `self.fence` unchanged.
    cmd_buffer: vk::CommandBuffer,
    fence:      vk::Fence,
    /// Per-frame command-buffer ring. On macOS-HVF + venus,
    /// `vkResetCommandBuffer` synchronously waits for the host
    /// worker to release the cb from the previous submit; the host
    /// can lag the guest by several frames after the fence is
    /// signalled. Cycling between N buffers gives the host enough
    /// time to fully release the cb at the other end of the ring
    /// before we touch it again. N=2 is enough in practice on our
    /// stack; bump if a workload demands more in-flight frames.
    cmd_buffers: Vec<vk::CommandBuffer>,
    fences:      Vec<vk::Fence>,
    /// `true` for slots that have been submitted at least once. The
    /// first use of each slot skips the wait_for_fences (no prior
    /// submission to wait for, and venus does not always honour
    /// `FENCE_CREATE_SIGNALED` on imported fences).
    submitted:   Vec<bool>,
    frame_idx:   usize,

    /* Bundle dispatch state. Populated by `load_bundle()`; consumed
     * per-frame by `render_to_buffer()`. */
    op_pipelines: HashMap<u32, OpPipelines>,
    op_frames:    HashMap<u32, OpFrameResources>,
    resources:    HashMap<u32, Resource>,

    /* Staging buffers for the next frame. Caller pushes via
     * set_rect_nodes / set_texture_batches; render_to_buffer drains. */
    rect_nodes:      Vec<SceneNode>,
    texture_batches: Vec<TextureBatch>,
    path_nodes:      Vec<PathNode>,
    glyph_run_batches: Vec<GlyphRunBatch>,

    physical_trace: Option<crate::physical::TraceKernel>,

    /// Last instance count we logged; suppresses spam.
    last_logged_count: u32,
}

impl HeadlessRenderer {
    /// Create a headless renderer that targets an `extent.width ×
    /// extent.height` BGRA8 image. Picks the first physical device
    /// that exposes a graphics queue. No surface / present support.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        // SAFETY: loads the system Vulkan loader library (`libvulkan`).
        let entry = unsafe { ash::Entry::load() }
            .context("ash::Entry::load — install vulkan-loader (lavapipe/venus/vendor)")?;

        let instance = create_instance(&entry)?;
        let (physical_device, queue_family) = pick_physical_device(&instance, vk::QueueFlags::GRAPHICS, vk::API_VERSION_1_0)?;
        log_physical_device(&instance, physical_device);
        let device = create_device(&instance, physical_device, queue_family)?;
        // SAFETY: `queue_family` was verified to have >= 1 queue on `device`.
        let queue = unsafe { device.get_device_queue(queue_family, 0) };

        let extent = vk::Extent2D { width, height };

        /* Allocate render target image. */
        // SAFETY: `instance` owns `physical_device`.
        let mem_props = unsafe {
            instance.get_physical_device_memory_properties(physical_device)
        };
        let (color_image, color_memory) = create_color_image(
            &device, &mem_props, extent, COLOR_FORMAT)?;
        let color_view = create_image_view(&device, color_image, COLOR_FORMAT)?;

        let render_pass = create_render_pass(&device, COLOR_FORMAT)?;
        let framebuffer = create_framebuffer(
            &device, render_pass, color_view, extent)?;

        /* Allocate readback buffer. 4 bytes/pixel for BGRA8. */
        let readback_size = (width as vk::DeviceSize) * (height as vk::DeviceSize) * 4;
        let (readback_buffer, readback_memory) = create_buffer(
            &device, &mem_props, readback_size,
            vk::BufferUsageFlags::TRANSFER_DST,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;

        /* Ring depth = 2 is enough on observed macOS-HVF + venus
         * latency; bump if a workload demands more in-flight frames.
         * See comment on `cmd_buffers` field for the rationale. */
        const RING_DEPTH: u32 = 2;
        let (cmd_pool, cmd_buffers) =
            create_command_pool(&device, queue_family, RING_DEPTH)?;

        /* Fences are created unsignaled; we explicitly skip the first
         * wait on each slot via the `submitted` flag. */
        let fence_info = vk::FenceCreateInfo::default();
        let mut fences = Vec::with_capacity(RING_DEPTH as usize);
        for _ in 0..RING_DEPTH {
            // SAFETY: `device` is valid and `fence_info` is self-contained.
            fences.push(unsafe { device.create_fence(&fence_info, None) }
                .context("create_fence")?);
        }
        let cmd_buffer = cmd_buffers[0];
        let fence = fences[0];
        let submitted = vec![false; RING_DEPTH as usize];

        Ok(Self {
            _entry: entry, instance,
            physical_device, queue_family,
            device, queue,
            extent,
            color_image, color_memory, color_view,
            render_pass, framebuffer,
            readback_buffer, readback_memory, readback_size,
            cmd_pool, cmd_buffer, fence, cmd_buffers, fences, submitted,
            /* Start at usize::MAX so first advance lands on slot 0. */
            frame_idx: usize::MAX,
            op_pipelines: HashMap::new(),
            op_frames:    HashMap::new(),
            resources:    HashMap::new(),
            rect_nodes:   Vec::new(),
            texture_batches: Vec::new(),
            path_nodes:   Vec::new(),
            glyph_run_batches: Vec::new(),
            physical_trace: None,
            last_logged_count: u32::MAX,
        })
    }

    /// Vulkan device selected for this renderer.
    pub fn physical_device_name(&self) -> String {
        // SAFETY: the instance owns this physical device.
        let props = unsafe { self.instance.get_physical_device_properties(self.physical_device) };
        props.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Geometry and albedo bytes written into the Vulkan scene buffer since creation.
    pub fn physical_triangle_upload_bytes(&self) -> u64 {
        self.physical_trace.as_ref().map_or(0, |t| t.triangle_upload_bytes)
    }

    /// Integrate diffuse surface radiance into a top-down linear RGBA32F image.
    pub fn trace_physical(&mut self, triangles: &[crate::physical::TraceTriangle],
                          view: &crate::physical::TraceView, samples: u32,
                          max_bounces: u32) -> Result<Vec<[f32; 4]>> {
        crate::physical::validate(self.extent, triangles, view, samples, max_bounces)?;
        if self.physical_trace.is_none() {
            // SAFETY: the renderer owns the instance, device and selected queue family.
            let (props, families, version) = unsafe {
                (self.instance.get_physical_device_memory_properties(self.physical_device),
                 self.instance.get_physical_device_queue_family_properties(self.physical_device),
                 self.instance.get_physical_device_properties(self.physical_device).api_version)
            };
            anyhow::ensure!(families[self.queue_family as usize].queue_flags.contains(vk::QueueFlags::COMPUTE),
                            "the selected Vulkan queue lacks compute support");
            self.physical_trace = Some(crate::physical::TraceKernel::new(
                &self.device, &props, self.queue_family, version, self.extent, None, u64::MAX)?);
        }
        let kernel = self.physical_trace.as_mut().context("missing trace pipeline")?;
        anyhow::ensure!(!kernel.has_effect(), "physical trace has an active extension");
        kernel.draw(self.queue, triangles, view, samples, max_bounces, 1.0)
    }

    /// Install the exact two-pass profile in an unused owner-local device.
    pub fn activate_physical_bundle(&mut self, bundle: &fresco_bundle::physical::PhysicalBundle,
                                    storage_limit: u64) -> Result<u64> {
        anyhow::ensure!(self.physical_trace.is_none(), "physical dispatch already configured");
        // SAFETY: the selected device and queue family belong to this instance.
        let (props, families, version) = unsafe {
            (self.instance.get_physical_device_memory_properties(self.physical_device),
             self.instance.get_physical_device_queue_family_properties(self.physical_device),
             self.instance.get_physical_device_properties(self.physical_device).api_version)
        };
        anyhow::ensure!(vk::api_version_variant(version) == 0 && version >= vk::API_VERSION_1_1,
                        "physical bundle requires Vulkan 1.1 for SPIR-V 1.3");
        anyhow::ensure!(families[self.queue_family as usize].queue_flags.contains(vk::QueueFlags::COMPUTE),
                        "compute unsupported");
        let kernel = crate::physical::TraceKernel::new(&self.device,&props,self.queue_family,version,self.extent,
                                                       Some(bundle),storage_limit)?;
        let charged=kernel.storage_bytes;
        self.physical_trace=Some(kernel);
        Ok(charged)
    }

    /// Integrate a scene, run its two admitted passes and wait for the fence.
    pub fn trace_with_gain(&mut self, triangles: &[crate::physical::TraceTriangle],
                           view: &crate::physical::TraceView, gain: f32)
                           -> Result<Vec<[f32;4]>,crate::physical::EffectError> {
        self.physical_trace.as_mut().ok_or(crate::physical::EffectError::Invalid)?
            .draw_with_gain(self.queue,triangles,view,gain)
    }

    /// AOT-compile every op in `bundle_path` and register by op-id.
    /// Same machinery as the windowed Renderer's load_bundle — pipelines
    /// + per-op frame resources land here so the per-frame recording
    /// (M2.4c) can dispatch by op-id.
    ///
    /// Op-ID collisions against already-registered ops fail closed instead
    /// of silently overwriting with a last-loaded winner.
    pub fn load_bundle(&mut self, bundle_path: &Path) -> Result<()> {
        let bundle = fresco_bundle::Bundle::load(bundle_path)
            .with_context(|| format!("load bundle {}", bundle_path.display()))?;
        log::info!("bundle '{}' v{}: {} op(s) (scope={:?})",
            bundle.manifest.name,
            bundle.manifest.version,
            bundle.manifest.ops.len(),
            bundle.manifest.scope);

        ensure_no_op_collisions(&self.op_pipelines, &bundle)?;

        let max_instances = bundle.manifest.gpu_resources
            .get("max_instances")
            .and_then(|v| v.as_u64())
            .unwrap_or(65_536) as u32;

        let mut compiled: Vec<(u32, OpPipelines, OpFrameResources)> =
            Vec::with_capacity(bundle.manifest.ops.len());
        for op in bundle.ops() {
            let created = (|| -> Result<(OpPipelines, OpFrameResources)> {
                let pipelines = OpPipelines::create(
                    &self.device, op, self.render_pass, self.extent)?;
                let frame = match OpFrameResources::create(
                    &self.device, &self.instance, self.physical_device,
                    op_kind(op.id),
                    pipelines.compute_set_layout,
                    pipelines.render_set_layout,
                    max_instances)
                {
                    Ok(frame) => frame,
                    Err(err) => {
                        // SAFETY: pipelines were just created on self.device and never submitted.
                        unsafe { pipelines.destroy(&self.device); }
                        return Err(err);
                    }
                };
                frame.write_screen(self.extent.width, self.extent.height);
                Ok((pipelines, frame))
            })();
            match created {
                Ok((pipelines, frame)) => {
                    log::info!("  op {} '{}' → pipelines + buffers (cap {})",
                        op.id, op.name, max_instances);
                    compiled.push((op.id, pipelines, frame));
                }
                Err(err) => {
                    // SAFETY: compiled entries belong to self.device and were never submitted.
                    unsafe {
                        for (_, pipelines, frame) in compiled {
                            frame.destroy(&self.device);
                            pipelines.destroy(&self.device);
                        }
                    }
                    return Err(err);
                }
            }
        }
        for (op_id, pipelines, frame) in compiled {
            self.op_pipelines.insert(op_id, pipelines);
            self.op_frames.insert(op_id, frame);
        }
        Ok(())
    }

    /// Number of ops with compiled pipelines (post-`load_bundle`).
    pub fn op_count(&self) -> usize { self.op_pipelines.len() }

    /// Stage rect-op nodes for the next `render_to_buffer` call.
    pub fn set_rect_nodes(&mut self, nodes: Vec<SceneNode>) {
        self.rect_nodes = nodes;
    }

    /// Stage texture-op batches (one per slot) for the next render.
    pub fn set_texture_batches(&mut self, batches: Vec<TextureBatch>) {
        self.texture_batches = batches;
    }

    /// Stage path-op (rotated quad) nodes for the next render.
    pub fn set_path_nodes(&mut self, nodes: Vec<PathNode>) {
        self.path_nodes = nodes;
    }

    /// Stage glyph_run batches for the next render. One batch per
    /// distinct atlas slot; the renderer dispatches one compute +
    /// one indirect draw cycle per batch.
    pub fn set_glyph_run_batches(&mut self, batches: Vec<GlyphRunBatch>) {
        self.glyph_run_batches = batches;
    }

    /// SLOT_CLEAR / texture replacement notification: drop any cached
    /// per-slot descriptor that referenced the old ImageView. Applies
    /// to both Texture and GlyphRun ops since they share the per-slot
    /// descriptor pattern.
    pub fn invalidate_slot(&mut self, slot_id: u32) {
        if let Some(f) = self.op_frames.get_mut(&OP_ID_TEXTURE) {
            f.drop_texture_slot(slot_id);
        }
        if let Some(f) = self.op_frames.get_mut(&OP_ID_TEXT_GLYPH_RUN) {
            f.drop_texture_slot(slot_id);
        }
    }

    /// Drain pending CAS upload + clear requests. Called before
    /// `render_to_buffer`.
    pub fn process_uploads(
        &mut self,
        uploads: Vec<UploadRequest>,
        clears:  Vec<u32>,
    ) -> Result<()> {
        for slot_id in clears {
            if let Some(r) = self.resources.remove(&slot_id) {
                // SAFETY: wait for device idle before destroying the slot's texture handles.
                unsafe {
                    self.device.device_wait_idle().ok();
                    match r {
                        Resource::Texture(t) => t.destroy(&self.device),
                    }
                }
                self.invalidate_slot(slot_id);
                log::info!("freed resource slot={}", slot_id);
            }
        }
        for req in uploads {
            match req {
                UploadRequest::Texture { slot_id, bytes, width, height, format } => {
                    let tex = resource::upload_texture(
                        &self.device, self.queue, self.cmd_pool,
                        self.physical_device, &self.instance,
                        &bytes, width, height, format,
                    )?;
                    if let Some(prev) = self.resources.remove(&slot_id) {
                        // SAFETY: wait for device idle before destroying the replaced texture handles.
                        unsafe {
                            self.device.device_wait_idle().ok();
                            match prev {
                                Resource::Texture(t) => t.destroy(&self.device),
                            }
                        }
                    }
                    self.invalidate_slot(slot_id);
                    self.resources.insert(slot_id, Resource::Texture(tex));
                    log::info!("uploaded texture slot={} {}x{} {}B",
                        slot_id, width, height, bytes.len());
                }
                UploadRequest::TextureRegion {
                    slot_id, bytes, dst_x, dst_y, width, height,
                } => {
                    let Some(Resource::Texture(t)) = self.resources.get(&slot_id) else {
                        log::warn!("TextureRegion for slot={} but no image bound; \
                                    drop", slot_id);
                        continue;
                    };
                    let image = t.image;
                    resource::upload_texture_region(
                        &self.device, self.queue, self.cmd_pool,
                        self.physical_device, &self.instance,
                        image, &bytes, dst_x, dst_y, width, height,
                    )?;
                    log::info!("patched slot={} ({},{} {}x{}) {}B",
                        slot_id, dst_x, dst_y, width, height, bytes.len());
                }
            }
        }
        Ok(())
    }

    /// Render one frame into the off-screen image, copy pixels into
    /// the readback buffer, return. After this call, `read_pixels` /
    /// `read_pixels_vec` produce the rendered frame's pixels.
    ///
    /// Walks staged rect/texture data through the same compute +
    /// indirect-draw machinery the windowed Renderer uses; the only
    /// substantive difference is the post-draw image-layout transition
    /// + cmd_copy_image_to_buffer, replacing the windowed path's
    /// acquire/present.
    pub fn render_to_buffer(&mut self) -> Result<()> {
        let _ = self.render_to_buffer_with_progress()?;
        Ok(())
    }

    /// Render one frame into the off-screen image, copy pixels into the
    /// readback buffer, and return per-run queue progress counters.
    pub fn render_to_buffer_with_progress(&mut self) -> Result<RenderProgress> {
        let mut progress = RenderProgress::default();
        // SAFETY: `self` owns the Vulkan device, queue, command buffers, fences, pipelines, and frame buffers;
        // prior submissions on this ring slot are waited on before reusing `cmd_buffer` or host-mapped buffers.
        unsafe {
            /* Advance the command-buffer ring. If this slot has been
             * submitted before, wait on its fence — by the time the
             * ring wraps back, the host has had RING_DEPTH-1 frames
             * of slack to fully release the cb. First-use of each
             * slot has no prior submission to wait on. */
            self.frame_idx = self.frame_idx
                .wrapping_add(1) % self.cmd_buffers.len();
            self.cmd_buffer = self.cmd_buffers[self.frame_idx];
            self.fence      = self.fences[self.frame_idx];
            if self.submitted[self.frame_idx] {
                self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
                self.device.reset_fences(&[self.fence])?;
            }
            self.submitted[self.frame_idx] = true;
            /* Pre-record: build DrawPlan list. Same logic as windowed
             * Renderer. */
            let mut plans: Vec<DrawPlan> = Vec::new();

            if let (Some(pipes), Some(frame)) =
                (self.op_pipelines.get(&OP_ID_RECT),
                 self.op_frames.get(&OP_ID_RECT))
            {
                let n = frame.write_scene(&self.rect_nodes);
                if n < self.rect_nodes.len() as u32 {
                    log::warn!("rect nodes {} > cap {}; dropping excess",
                        self.rect_nodes.len(), frame.max_instances);
                }
                plans.push(DrawPlan {
                    compute_pipeline:  pipes.compute_pipeline,
                    compute_layout:    pipes.compute_pipe_layout,
                    compute_set:       frame.descriptor_set,
                    render_pipeline:   pipes.render_pipeline,
                    render_layout:     pipes.render_pipe_layout,
                    render_set:        frame.render_set
                        .expect("rect frame missing single render_set"),
                    counter_buf:       frame.counter_buf,
                    instance_buf:      frame.instance_buf,
                    n,
                    draw_instances:    n,
                });
            }

            /* Path-op plan: same shape as rect, just a different
             * (compute_pipeline, render_pipeline, frame). */
            if let (Some(pipes), Some(frame)) =
                (self.op_pipelines.get(&OP_ID_PATH),
                 self.op_frames.get(&OP_ID_PATH))
            {
                let n = frame.write_path_scene(&self.path_nodes);
                if n < self.path_nodes.len() as u32 {
                    log::warn!("path nodes {} > cap {}; dropping excess",
                        self.path_nodes.len(), frame.max_instances);
                }
                plans.push(DrawPlan {
                    compute_pipeline:  pipes.compute_pipeline,
                    compute_layout:    pipes.compute_pipe_layout,
                    compute_set:       frame.descriptor_set,
                    render_pipeline:   pipes.render_pipeline,
                    render_layout:     pipes.render_pipe_layout,
                    render_set:        frame.render_set
                        .expect("path frame missing single render_set"),
                    counter_buf:       frame.counter_buf,
                    instance_buf:      frame.instance_buf,
                    n,
                    draw_instances:    n,
                });
            }

            if let Some(batch) = self.texture_batches.first() {
                if self.texture_batches.len() > 1 {
                    log::warn!("only first texture batch rendered (POC limit; \
                                {} batches received)", self.texture_batches.len());
                }
                let view = self.resources.get(&batch.slot_id)
                    .map(|r| match r { Resource::Texture(t) => t.view });
                let pipes = self.op_pipelines.get(&OP_ID_TEXTURE);
                if let (Some(view), Some(pipes)) = (view, pipes) {
                    let device_ref = &self.device;
                    let frame = self.op_frames.get_mut(&OP_ID_TEXTURE)
                        .expect("texture op frame missing");
                    let n = frame.write_texture_scene(&batch.nodes);
                    let render_set = frame.ensure_texture_descriptor(
                        device_ref, batch.slot_id, view)?;
                    plans.push(DrawPlan {
                        compute_pipeline:  pipes.compute_pipeline,
                        compute_layout:    pipes.compute_pipe_layout,
                        compute_set:       frame.descriptor_set,
                        render_pipeline:   pipes.render_pipeline,
                        render_layout:     pipes.render_pipe_layout,
                        render_set,
                        counter_buf:       frame.counter_buf,
                        instance_buf:      frame.instance_buf,
                        n,
                        draw_instances:    n,
                    });
                } else if view.is_none() {
                    log::warn!("texture batch slot={} not bound; skipping",
                        batch.slot_id);
                }
            }

            /* Glyph_run plans: one per atlas slot. Each batch carries
             * (a) the SceneNode list (one per text run) and (b) the
             * per-glyph storage data. Per-slot dedicated buffers
             * (scene/glyphs/instance/counter) plus per-slot compute +
             * render descriptor sets are allocated lazily by
             * `ensure_glyph_slot`; this lets us emit one compute+draw
             * cycle per batch in a SINGLE render-pass instance, since
             * host writes to slot A's buffers don't race the GPU's
             * consumption of slot B's. The DrawPlan loop further down
             * already handles N independent plans correctly — each
             * batch becomes one more plan.
             *
             * Caller is expected to have placed `meta[1]` (glyph_offset)
             * in each scene node so the kernel reads from offset 0 of
             * THIS batch's per-slot glyphs buffer. */
            let glyph_pipes = self.op_pipelines.get(&OP_ID_TEXT_GLYPH_RUN)
                .map(|p| (p.compute_pipeline, p.compute_pipe_layout,
                          p.render_pipeline,  p.render_pipe_layout));
            if let Some((c_pipe, c_layout, r_pipe, r_layout)) = glyph_pipes {
                /* Disjoint-field borrows so frame (mut from op_frames)
                 * coexists with the iterator over glyph_run_batches and
                 * the lookups in resources. */
                let device_ref = &self.device;
                let resources  = &self.resources;
                let batches    = &self.glyph_run_batches;
                let frame = self.op_frames.get_mut(&OP_ID_TEXT_GLYPH_RUN)
                    .expect("glyph_run op frame missing");
                let max_instances = frame.max_instances;
                for batch in batches {
                    let Some(view) = resources.get(&batch.atlas_slot_id)
                        .map(|r| match r { Resource::Texture(t) => t.view })
                    else {
                        log::warn!("glyph_run batch atlas_slot={} not bound; \
                                    skipping", batch.atlas_slot_id);
                        continue;
                    };
                    let slot = frame.ensure_glyph_slot(
                        device_ref, batch.atlas_slot_id, view)?;
                    let n = slot.write_scene(&batch.nodes);
                    if n < batch.nodes.len() as u32 {
                        log::warn!("glyph_run nodes {} > cap {}; \
                                    dropping excess",
                            batch.nodes.len(), max_instances);
                    }
                    slot.write_glyphs(&batch.glyphs);
                    plans.push(DrawPlan {
                        compute_pipeline:  c_pipe,
                        compute_layout:    c_layout,
                        compute_set:       slot.compute_set,
                        render_pipeline:   r_pipe,
                        render_layout:     r_layout,
                        render_set:        slot.render_set,
                        counter_buf:       slot.counter_buf,
                        instance_buf:      slot.instance_buf,
                        n,
                        draw_instances:    batch.glyphs.len() as u32,
                    });
                }
            }

            /* No explicit reset_command_buffer here: the command pool was
             * created with RESET_COMMAND_BUFFER, so begin_command_buffer
             * with ONE_TIME_SUBMIT implicitly returns this cb to the
             * recording state. An explicit reset_command_buffer on
             * venus + macOS-HVF blocks indefinitely after the previous
             * fence has signalled — the host worker hasn't released
             * the cb back even though the fence reports completion. */
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(self.cmd_buffer, &begin)?;

            /* Compute passes: zero counter + dispatch traversal,
             * one cycle per plan. */
            for plan in &plans {
                self.device.cmd_fill_buffer(
                    self.cmd_buffer, plan.counter_buf, 0, vk::WHOLE_SIZE, 0);
                let counter_barrier = vk::BufferMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ
                                   | vk::AccessFlags::SHADER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .buffer(plan.counter_buf)
                    .offset(0).size(vk::WHOLE_SIZE);
                self.device.cmd_pipeline_barrier(
                    self.cmd_buffer,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[], &[counter_barrier], &[]);

                if plan.n > 0 {
                    self.device.cmd_bind_pipeline(
                        self.cmd_buffer,
                        vk::PipelineBindPoint::COMPUTE,
                        plan.compute_pipeline);
                    self.device.cmd_bind_descriptor_sets(
                        self.cmd_buffer,
                        vk::PipelineBindPoint::COMPUTE,
                        plan.compute_layout,
                        0, &[plan.compute_set], &[]);
                    let groups = (plan.n + 63) / 64;
                    self.device.cmd_dispatch(self.cmd_buffer, groups, 1, 1);
                    progress.compute_dispatches += 1;
                    progress.compute_nodes += plan.n;
                }

                let post = [
                    vk::BufferMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                        .dst_access_mask(vk::AccessFlags::HOST_READ)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .buffer(plan.counter_buf)
                        .offset(0).size(vk::WHOLE_SIZE),
                    vk::BufferMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .buffer(plan.instance_buf)
                        .offset(0).size(vk::WHOLE_SIZE),
                ];
                self.device.cmd_pipeline_barrier(
                    self.cmd_buffer,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::VERTEX_SHADER
                        | vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[], &post, &[]);
            }

            /* Render pass: clear + draws. */
            let clears = [vk::ClearValue {
                color: vk::ClearColorValue { float32: CLEAR_COLOR },
            }];
            let rp_begin = vk::RenderPassBeginInfo::default()
                .render_pass(self.render_pass)
                .framebuffer(self.framebuffer)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: self.extent,
                })
                .clear_values(&clears);
            self.device.cmd_begin_render_pass(
                self.cmd_buffer, &rp_begin, vk::SubpassContents::INLINE);

            if !plans.is_empty() {
                let viewports = [vk::Viewport {
                    x: 0.0, y: 0.0,
                    width:  self.extent.width  as f32,
                    height: self.extent.height as f32,
                    min_depth: 0.0, max_depth: 1.0,
                }];
                let scissors = [vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: self.extent,
                }];
                self.device.cmd_set_viewport(self.cmd_buffer, 0, &viewports);
                self.device.cmd_set_scissor(self.cmd_buffer, 0, &scissors);
            }
            for plan in &plans {
                if plan.draw_instances == 0 { continue; }
                self.device.cmd_bind_pipeline(
                    self.cmd_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    plan.render_pipeline);
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    plan.render_layout,
                    0, &[plan.render_set], &[]);
                self.device.cmd_draw(self.cmd_buffer, 4, plan.draw_instances, 0, 0);
                progress.draw_calls += 1;
                progress.drawn_instances += plan.draw_instances;
            }
            self.device.cmd_end_render_pass(self.cmd_buffer);

            /* Post-render: image layout COLOR_ATTACHMENT_OPTIMAL →
             * TRANSFER_SRC_OPTIMAL, then copy to readback buffer.
             * Replaces the windowed path's acquire/present. */
            transition_image(
                &self.device, self.cmd_buffer, self.color_image,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER);

            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0).buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0, base_array_layer: 0, layer_count: 1,
                })
                .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .image_extent(vk::Extent3D {
                    width: self.extent.width, height: self.extent.height, depth: 1,
                });
            self.device.cmd_copy_image_to_buffer(
                self.cmd_buffer, self.color_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.readback_buffer, &[region]);

            self.device.end_command_buffer(self.cmd_buffer)?;
            self.device.reset_fences(&[self.fence])?;
            let submit = vk::SubmitInfo::default()
                .command_buffers(std::slice::from_ref(&self.cmd_buffer));
            atrium_trace::begin("guest.compute.submit");
            self.device.queue_submit(self.queue, &[submit], self.fence)?;
            atrium_trace::end("guest.compute.submit");
            atrium_trace::begin("guest.compute.wait_fence");
            self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
            atrium_trace::end("guest.compute.wait_fence");
            progress.submissions = 1;

            /* Counter readback (verification logging — same as windowed). */
            if let Some(frame) = self.op_frames.get(&OP_ID_RECT) {
                let n = frame.read_counter();
                if n != self.last_logged_count {
                    log::info!("rect compute: {} instance(s) emitted", n);
                    self.last_logged_count = n;
                }
            }
            for op_id in [OP_ID_RECT, OP_ID_TEXTURE, OP_ID_PATH] {
                if let Some(frame) = self.op_frames.get(&op_id) {
                    progress.counter_instances += frame.read_counter();
                }
            }
        }
        Ok(progress)
    }

    /// Width × height of the off-screen render target.
    pub fn extent(&self) -> (u32, u32) { (self.extent.width, self.extent.height) }

    /// Clear the render target to `color` (via a real render pass)
    /// and copy the pixels back into the host staging buffer. Returns
    /// once the GPU is idle and `read_pixels` can be called.
    ///
    /// Uses `cmd_begin_render_pass` with `LOAD_OP_CLEAR` so the
    /// render-pass machinery is exercised — same code path the future
    /// `record_frame` will use, just without any draws inside.
    ///
    /// `color` is a BGRA8 quadruple (each component 0..=255).
    pub fn clear_and_readback(&mut self, color: [u8; 4]) -> Result<()> {
        // SAFETY: `self` owns the command buffer, render pass, framebuffer, color image, readback buffer, and fence.
        unsafe {
            self.device.reset_command_buffer(
                self.cmd_buffer, vk::CommandBufferResetFlags::empty())?;

            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(self.cmd_buffer, &begin)?;

            /* Begin render pass — clears via LOAD_OP_CLEAR. The render
             * pass's initial_layout is UNDEFINED (we don't care about
             * the previous contents), and final_layout is
             * COLOR_ATTACHMENT_OPTIMAL (we transition to TRANSFER_SRC
             * ourselves below). */
            let clear_value = vk::ClearValue {
                color: vk::ClearColorValue { float32: [
                    color[2] as f32 / 255.0,
                    color[1] as f32 / 255.0,
                    color[0] as f32 / 255.0,
                    color[3] as f32 / 255.0,
                ]},
            };
            let clears = [clear_value];
            let rp_begin = vk::RenderPassBeginInfo::default()
                .render_pass(self.render_pass)
                .framebuffer(self.framebuffer)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: self.extent,
                })
                .clear_values(&clears);
            self.device.cmd_begin_render_pass(
                self.cmd_buffer, &rp_begin, vk::SubpassContents::INLINE);
            /* No draws yet — M2.4c lands compute + indirect draw here. */
            self.device.cmd_end_render_pass(self.cmd_buffer);

            /* COLOR_ATTACHMENT_OPTIMAL → TRANSFER_SRC_OPTIMAL  for the
             * upcoming copy-to-buffer. */
            transition_image(
                &self.device, self.cmd_buffer, self.color_image,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER);

            /* Copy image → readback buffer. */
            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(0).buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0, base_array_layer: 0, layer_count: 1,
                })
                .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .image_extent(vk::Extent3D {
                    width: self.extent.width, height: self.extent.height, depth: 1,
                });
            self.device.cmd_copy_image_to_buffer(
                self.cmd_buffer, self.color_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.readback_buffer, &[region]);

            self.device.end_command_buffer(self.cmd_buffer)?;

            /* Reset + submit + wait. Simple synchronous pattern; enough
             * for the smoke-test path. */
            self.device.reset_fences(&[self.fence])?;
            let submit = vk::SubmitInfo::default()
                .command_buffers(std::slice::from_ref(&self.cmd_buffer));
            atrium_trace::begin("guest.draw.submit");
            self.device.queue_submit(self.queue, &[submit], self.fence)?;
            atrium_trace::end("guest.draw.submit");
            atrium_trace::begin("guest.draw.wait_fence");
            self.device.wait_for_fences(&[self.fence], true, u64::MAX)?;
            atrium_trace::end("guest.draw.wait_fence");
        }
        Ok(())
    }

    /// Read the most-recently-written pixels into a borrowed slice.
    /// `dst.len()` must equal `width * height * 4` (BGRA8).
    pub fn read_pixels(&self, dst: &mut [u8]) -> Result<()> {
        if dst.len() as vk::DeviceSize != self.readback_size {
            return Err(anyhow!(
                "read_pixels: dst.len()={} but readback buffer is {} bytes",
                dst.len(), self.readback_size));
        }
        // SAFETY: `readback_memory` is host-visible/coherent and `dst.len() == readback_size`.
        unsafe {
            let p = self.device.map_memory(
                self.readback_memory, 0, self.readback_size,
                vk::MemoryMapFlags::empty())?;
            std::ptr::copy_nonoverlapping(
                p as *const u8, dst.as_mut_ptr(), dst.len());
            self.device.unmap_memory(self.readback_memory);
        }
        Ok(())
    }

    /// Convenience: allocate a fresh `Vec<u8>` and read pixels into it.
    pub fn read_pixels_vec(&self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; self.readback_size as usize];
        self.read_pixels(&mut buf)?;
        Ok(buf)
    }
}

impl Drop for HeadlessRenderer {
    fn drop(&mut self) {
        // SAFETY: `device_wait_idle` retires all GPU work before destroying owned Vulkan objects in reverse creation order.
        unsafe {
            let _ = self.device.device_wait_idle();
            drop(self.physical_trace.take());
            for (_, r) in self.resources.drain() {
                match r {
                    Resource::Texture(t) => t.destroy(&self.device),
                }
            }
            for (_, f) in self.op_frames.drain() {
                f.destroy(&self.device);
            }
            for (_, p) in self.op_pipelines.drain() {
                p.destroy(&self.device);
            }
            /* `self.fence` is an alias into `self.fences`; don't free
             * it twice. Same for `self.cmd_buffer` aliasing into
             * `self.cmd_buffers` (cmd buffers are freed implicitly
             * when the pool is destroyed). */
            for f in self.fences.drain(..) {
                self.device.destroy_fence(f, None);
            }
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_framebuffer(self.framebuffer, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_image_view(self.color_view, None);
            self.device.destroy_image(self.color_image, None);
            self.device.free_memory(self.color_memory, None);
            self.device.destroy_buffer(self.readback_buffer, None);
            self.device.free_memory(self.readback_memory, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
        let _ = self.physical_device;
    }
}

// ── helpers ──────────────────────────────────────────────────────────

pub(crate) fn create_instance(entry: &ash::Entry) -> Result<ash::Instance> {
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"fresco-vulkan-headless")
        .application_version(vk::make_api_version(0, 0, 1, 0))
        .engine_name(c"fresco")
        .engine_version(vk::make_api_version(0, 0, 1, 0))
        .api_version(vk::API_VERSION_1_3);

    /* Always-on extensions: portability_enumeration is needed on macOS
     * (MoltenVK reports as a portable Vulkan implementation). On real
     * Vulkan loaders it's a no-op. */
    let exts: Vec<*const c_char> = vec![
        ash::khr::portability_enumeration::NAME.as_ptr(),
        ash::khr::get_physical_device_properties2::NAME.as_ptr(),
    ];

    let create_flags = vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;

    let info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .enabled_extension_names(&exts)
        .flags(create_flags);

    // SAFETY: `entry` is loaded and all `info` / extension name pointers remain live for the call.
    Ok(unsafe { entry.create_instance(&info, None) }
        .context("create_instance")?)
}

pub(crate) fn pick_physical_device(instance: &ash::Instance, required: vk::QueueFlags, min_version: u32)
    -> Result<(vk::PhysicalDevice, u32)>
{
    /* Prefer hardware GPUs over the CPU-software lavapipe fallback.
     * Order:
     *   1. discrete GPU
     *   2. integrated GPU      (Atrium's typical case: venus on
     *                           Apple Silicon hosts, or D5+ native
     *                           FreeBSD on integrated hardware)
     *   3. virtual GPU
     *   4. anything else with a graphics queue (lavapipe lands here)
     * Within each tier, the first enumerated match wins. */
    // SAFETY: `instance` is a live Vulkan instance.
    let devices = unsafe { instance.enumerate_physical_devices() }?;
    let mut by_type: [Option<(vk::PhysicalDevice, u32)>; 4] = [None; 4];
    for &pd in &devices {
        // SAFETY: `pd` was returned by `instance.enumerate_physical_devices()`.
        let qf = unsafe { instance.get_physical_device_queue_family_properties(pd) };
        let Some(i) = qf.iter().position(
            |p| p.queue_count > 0 && p.queue_flags.contains(required)) else { continue };

        // SAFETY: `pd` belongs to `instance`.
        let props = unsafe { instance.get_physical_device_properties(pd) };
        if vk::api_version_variant(props.api_version) != 0 || props.api_version < min_version { continue; }
        let bucket = match props.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU   => 0,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
            vk::PhysicalDeviceType::VIRTUAL_GPU    => 2,
            _                                      => 3,
        };
        if by_type[bucket].is_none() {
            by_type[bucket] = Some((pd, i as u32));
        }
    }
    by_type.into_iter()
        .flatten()
        .next()
        .ok_or_else(|| anyhow!("no compatible Vulkan device and queue for {required:?}"))
}

fn log_physical_device(instance: &ash::Instance, pd: vk::PhysicalDevice) {
    // SAFETY: `pd` belongs to `instance`.
    let props = unsafe { instance.get_physical_device_properties(pd) };
    let name = props.device_name_as_c_str()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "<invalid>".into());
    let api  = props.api_version;
    log::info!("vulkan headless device: {name} (api {}.{}.{})",
        vk::api_version_major(api),
        vk::api_version_minor(api),
        vk::api_version_patch(api));
}

pub(crate) fn create_device(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
) -> Result<ash::Device> {
    let queue_priorities = [1.0f32];
    let queue_info = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(queue_family)
        .queue_priorities(&queue_priorities);

    /* portability_subset must be enabled when the implementation is
     * non-conformant (MoltenVK on macOS); harmless to probe and skip
     * if the device doesn't expose it (real vendor Vulkan, lavapipe). */
    // SAFETY: `physical_device` belongs to `instance`.
    let avail = unsafe { instance.enumerate_device_extension_properties(physical_device) }?;
    let has_portability = avail.iter().any(|e| {
        e.extension_name_as_c_str().ok() == Some(ash::khr::portability_subset::NAME)
    });
    let mut exts: Vec<*const c_char> = Vec::new();
    if has_portability {
        exts.push(ash::khr::portability_subset::NAME.as_ptr());
    }

    let queues = [queue_info];
    let info = vk::DeviceCreateInfo::default()
        .queue_create_infos(&queues)
        .enabled_extension_names(&exts);

    // SAFETY: `physical_device` belongs to `instance` and `info` / `exts` remain live for the call.
    Ok(unsafe { instance.create_device(physical_device, &info, None) }
        .context("create_device")?)
}

fn create_color_image(
    device:     &ash::Device,
    mem_props:  &vk::PhysicalDeviceMemoryProperties,
    extent:     vk::Extent2D,
    format:     vk::Format,
) -> Result<(vk::Image, vk::DeviceMemory)> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT
             | vk::ImageUsageFlags::TRANSFER_SRC
             | vk::ImageUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    // SAFETY: `device` is valid and `info` is self-contained.
    let image = unsafe { device.create_image(&info, None) }?;

    // SAFETY: `image` was created on `device`.
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(
        mem_props, req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size).memory_type_index(mem_type);
    // SAFETY: `device` is valid and `alloc` satisfies `req`.
    let memory = unsafe { device.allocate_memory(&alloc, None) }?;
    // SAFETY: `image` and `memory` belong to `device` and satisfy alignment/size.
    unsafe { device.bind_image_memory(image, memory, 0) }?;

    Ok((image, memory))
}

fn create_image_view(
    device: &ash::Device,
    image:  vk::Image,
    format: vk::Format,
) -> Result<vk::ImageView> {
    let info = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0, level_count: 1,
            base_array_layer: 0, layer_count: 1,
        });
    // SAFETY: `image` is a live 2D image on `device` with matching `format`.
    Ok(unsafe { device.create_image_view(&info, None) }?)
}

pub(crate) fn create_buffer(
    device:    &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size:      vk::DeviceSize,
    usage:     vk::BufferUsageFlags,
    props:     vk::MemoryPropertyFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory)> {
    let (buffer,memory,_) = create_bounded_buffer(device,mem_props,size,usage,props,u64::MAX)?;
    Ok((buffer,memory))
}

pub(crate) fn create_bounded_buffer(
    device: &ash::Device, mem_props: &vk::PhysicalDeviceMemoryProperties, size: vk::DeviceSize,
    usage: vk::BufferUsageFlags, props: vk::MemoryPropertyFlags, limit: u64,
) -> Result<(vk::Buffer,vk::DeviceMemory,u64)> {
    let info = vk::BufferCreateInfo::default()
        .size(size).usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    // SAFETY: the buffer and any allocated memory remain owned here until
    // binding succeeds. On failure they have never been submitted to a queue.
    let allocated = unsafe {
        let buf = device.create_buffer(&info, None)?;
        let req = device.get_buffer_memory_requirements(buf);
        if req.size > limit {
            device.destroy_buffer(buf,None);
            anyhow::bail!("physical storage allocation exceeds owner grant");
        }
        let allocation = find_memory_type(mem_props, req.memory_type_bits, props).and_then(|kind| {
            let alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(kind);
            Ok(device.allocate_memory(&alloc, None)?)
        });
        let memory = match allocation {
            Ok(memory) => memory,
            Err(e) => { device.destroy_buffer(buf, None); return Err(e); }
        };
        if let Err(e) = device.bind_buffer_memory(buf, memory, 0) {
            device.destroy_buffer(buf, None);
            device.free_memory(memory, None);
            return Err(e.into());
        }
        (buf, memory, req.size)
    };
    Ok(allocated)
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    needed:  vk::MemoryPropertyFlags,
) -> Result<u32> {
    for i in 0..props.memory_type_count {
        let bit = 1u32 << i;
        if (type_bits & bit) != 0
           && props.memory_types[i as usize].property_flags.contains(needed)
        {
            return Ok(i);
        }
    }
    Err(anyhow!("no memory type matches bits={type_bits:#x} props={needed:?}"))
}

fn create_command_pool(
    device: &ash::Device, queue_family: u32, count: u32,
) -> Result<(vk::CommandPool, Vec<vk::CommandBuffer>)> {
    let info = vk::CommandPoolCreateInfo::default()
        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
        .queue_family_index(queue_family);
    // SAFETY: `device` is valid and `queue_family` is active on it.
    let pool = unsafe { device.create_command_pool(&info, None) }?;
    let alloc = vk::CommandBufferAllocateInfo::default()
        .command_pool(pool)
        .level(vk::CommandBufferLevel::PRIMARY)
        .command_buffer_count(count);
    // SAFETY: `pool` belongs to `device`.
    let bufs = unsafe { device.allocate_command_buffers(&alloc) }?;
    Ok((pool, bufs))
}

fn create_render_pass(device: &ash::Device, format: vk::Format)
    -> Result<vk::RenderPass>
{
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        /* Headless: end in COLOR_ATTACHMENT_OPTIMAL; the caller
         * transitions to TRANSFER_SRC_OPTIMAL before copy-to-buffer. */
        .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);

    let color_ref = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref);

    let dependency = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::empty())
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);

    let attachments = [attachment];
    let subpasses   = [subpass];
    let deps        = [dependency];
    let info = vk::RenderPassCreateInfo::default()
        .attachments(&attachments)
        .subpasses(&subpasses)
        .dependencies(&deps);
    // SAFETY: `device` is valid and attachment/subpass slices remain live for the call.
    Ok(unsafe { device.create_render_pass(&info, None) }?)
}

fn create_framebuffer(
    device:      &ash::Device,
    render_pass: vk::RenderPass,
    view:        vk::ImageView,
    extent:      vk::Extent2D,
) -> Result<vk::Framebuffer> {
    let attachments = [view];
    let info = vk::FramebufferCreateInfo::default()
        .render_pass(render_pass)
        .attachments(&attachments)
        .width(extent.width)
        .height(extent.height)
        .layers(1);
    // SAFETY: `render_pass` and `view` belong to `device`.
    Ok(unsafe { device.create_framebuffer(&info, None) }?)
}

fn transition_image(
    device:        &ash::Device,
    cb:            vk::CommandBuffer,
    image:         vk::Image,
    old_layout:    vk::ImageLayout,
    new_layout:    vk::ImageLayout,
    src_access:    vk::AccessFlags,
    dst_access:    vk::AccessFlags,
    src_stage:     vk::PipelineStageFlags,
    dst_stage:     vk::PipelineStageFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0, level_count: 1,
            base_array_layer: 0, layer_count: 1,
        });
    // SAFETY: `cb` is recording on `device` and `image` belongs to `device`.
    unsafe {
        device.cmd_pipeline_barrier(
            cb, src_stage, dst_stage, vk::DependencyFlags::empty(),
            &[], &[], &[barrier]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smoke-test: create a 64×64 headless renderer, clear to a known
    /// BGRA color via a real render pass, read back, verify every
    /// pixel matches.
    ///
    /// This test requires a Vulkan loader to be available
    /// (lavapipe / venus / vendor / MoltenVK on macOS). If none is
    /// available the test is skipped (init returns Err).
    #[test]
    fn clear_64x64_red_round_trip() {
        let mut r = match HeadlessRenderer::new(64, 64) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipping: no Vulkan loader available ({e})");
                return;
            }
        };

        let color = [0x00, 0x00, 0xFF, 0xFF];  /* BGRA = pure red */
        r.clear_and_readback(color).expect("clear_and_readback");
        let pixels = r.read_pixels_vec().expect("read_pixels");

        assert_eq!(pixels.len(), 64 * 64 * 4);

        // Red and opaque are endpoints in both linear and sRGB encoding.
        let nonred = pixels.chunks_exact(4).filter(|px| *px != color).count();
        assert_eq!(nonred, 0, "expected all-red, found {nonred} divergent pixels");
    }

    /// Test bundle loading: AOT-compile the atrium-core bundle's
    /// pipelines + allocate per-op frame resources. Skipped if the
    /// bundle's SPIR-V hasn't been built yet (run
    /// `bundles/atrium-core/build.sh` to generate).
    #[test]
    fn load_atrium_core_bundle() {
        let bundle_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .join("bundles/atrium-core");

        /* Skip if SPIR-V hasn't been built. The CI lane (M3) will
         * have build.sh run as a pre-test step. */
        if !bundle_path.join("compute/op_rectangle.comp.spv").exists() {
            eprintln!("skipping: SPIR-V not built (run bundles/atrium-core/build.sh)");
            return;
        }

        let mut r = match HeadlessRenderer::new(256, 256) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("skipping: no Vulkan loader available ({e})");
                return;
            }
        };

        r.load_bundle(&bundle_path).expect("load_bundle");
        assert!(r.op_count() >= 2, "atrium-core has rect + texture, got {}", r.op_count());
    }

    /// End-to-end render: 10 rect nodes through compute + draw.
    /// Validates: scene buffer write → compute dispatch → atomic counter
    /// → instance buffer → indirect draw → render pass → image-to-buffer
    /// copy → host readback.
    ///
    /// Skipped if SPIR-V or Vulkan loader missing.
    #[test]
    fn render_10_rects_end_to_end() {
        let bundle_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent().unwrap()
            .join("bundles/atrium-core");
        if !bundle_path.join("compute/op_rectangle.comp.spv").exists() {
            eprintln!("skipping: SPIR-V not built");
            return;
        }
        let mut r = match HeadlessRenderer::new(512, 512) {
            Ok(r) => r,
            Err(e) => { eprintln!("skipping: {e}"); return; }
        };
        r.load_bundle(&bundle_path).expect("load_bundle");

        /* 10 rects across the screen — opaque white to be obvious. */
        let mut nodes = Vec::new();
        for i in 0..10 {
            nodes.push(SceneNode {
                position: [10.0 + i as f32 * 40.0, 100.0],
                size:     [30.0, 30.0],
                color:    [1.0, 1.0, 1.0, 1.0],
                ..Default::default()
            });
        }
        r.set_rect_nodes(nodes);

        r.render_to_buffer().expect("render_to_buffer");

        let pixels = r.read_pixels_vec().expect("read_pixels");
        assert_eq!(pixels.len(), 512 * 512 * 4);

        /* The cleared (teal) background should not be the entire image —
         * count pixels that are clearly NOT teal (i.e. our white rects). */
        let mut white_pixels = 0;
        for px in pixels.chunks_exact(4) {
            let (b, g, r) = (px[0], px[1], px[2]);
            if b > 0xC0 && g > 0xC0 && r > 0xC0 {
                white_pixels += 1;
            }
        }
        /* 10 rects × 30×30 = 9000 white pixels expected (give or take
         * AA, sRGB rounding). Lower bound is the verification: did the
         * compute kernel + draw actually produce non-clear pixels? */
        assert!(white_pixels > 1000,
            "expected white rect pixels, found {white_pixels}");
    }

    #[test]
    fn colliding_bundle_op_id_is_rejected_without_overwriting_existing() {
        let mut existing = std::collections::HashMap::new();
        existing.insert(0x6001u32, "public-swizzle");

        // Build a valid temporary bundle claiming the colliding op 0x6001.
        let dir = std::env::temp_dir().join(format!(
            "fresco-vulkan-collision-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("compute")).unwrap();
        std::fs::create_dir_all(dir.join("pipelines")).unwrap();
        let valid_spv = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("shaders/physical.comp.spv");
        std::fs::copy(&valid_spv, dir.join("compute/a.spv")).unwrap();
        std::fs::copy(&valid_spv, dir.join("pipelines/a.vert.spv")).unwrap();
        std::fs::copy(&valid_spv, dir.join("pipelines/a.frag.spv")).unwrap();
        std::fs::write(
            dir.join("manifest.json"),
            r#"{
                "name": "vendor-restricted",
                "version": 1,
                "scope": "vendor-shared",
                "ops": [
                    { "id": 24577, "name": "preserve", "compute_entry": "compute/a.spv:main", "render_pipeline": "pipelines/a" }
                ]
            }"#,
        )
        .unwrap();
        let bundle = fresco_bundle::Bundle::load(&dir).expect("load temp bundle");
        let _ = std::fs::remove_dir_all(&dir);

        let err = ensure_no_op_collisions(&existing, &bundle)
            .expect_err("colliding op-id across bundles must be rejected");
        assert!(
            err.to_string().contains("0x6001"),
            "unexpected error: {err}"
        );
        assert_eq!(existing.get(&0x6001), Some(&"public-swizzle"));
    }
}

/// Reject any bundle whose manifest claims an op-id already present in
/// `existing`, preventing silent last-loaded-winner overwrites.
pub(crate) fn ensure_no_op_collisions<V>(
    existing: &std::collections::HashMap<u32, V>,
    bundle: &fresco_bundle::Bundle,
) -> Result<()> {
    for op in bundle.ops() {
        if existing.contains_key(&op.id) {
            anyhow::bail!(
                "op-id {:#x} ('{}') from bundle '{}' (scope={:?}) collides with an already-registered op",
                op.id,
                op.name,
                bundle.manifest.name,
                bundle.manifest.scope,
            );
        }
    }
    Ok(())
}
