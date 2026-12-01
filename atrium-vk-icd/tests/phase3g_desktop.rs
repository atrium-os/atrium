//! Phase 3G Desktop Rendering & Runtime `NumWorkgroups` end-to-end validation
//! through `atrium-vk-icd` C ABI against a live `Tier2Backend` + `Tier2Registry` +
//! `atrium-spv-compile` daemon.
//!
//! Exercises:
//! 1. Live `BuiltIn::NumWorkgroups` end-to-end dispatch across multi-D grids
//!    via `vkCmdDispatch`, verifying `atrium_spv_runtime::atrium_num_workgroups_*`.
//! 2. Core Phase 3G Vulkan graphics primitives:
//!    - storage-buffer vertex fetch + `vkCmdDraw` instancing (`InstanceIndex`)
//!    - sampled image upload via `vkCmdCopyBufferToImage` + `COMBINED_IMAGE_SAMPLER`
//!    - dynamic `vkCmdSetViewport` & `vkCmdSetScissor` clipping
//!    - `B8G8R8A8_SRGB` target clear + alpha blending (`SRC_ALPHA` / `ONE_MINUS_SRC_ALPHA`)
//!    - `vkCmdCopyImageToBuffer` readback + `vkWaitForFences` synchronization
//! 3. All 4 Fresco desktop pipelines (`op_rectangle`/`pipe_rectangle`,
//!    `op_path`/`pipe_path`, `op_texture`/`pipe_texture`,
//!    `op_glyph_run`/`pipe_glyph_run`) driven through `atrium-vk-icd` ->
//!    `Tier2Backend`, reporting queue progress and matching
//!    `fresco_compute::reference::render` under the published pixel tolerance.

mod common;

use std::ffi::{c_char, c_void};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct_gpu_host::{Backend, Listener, Tier2Backend, Tier2Registry};
use ash::vk::{self, Handle};
use atrium_spv_loader::LoaderConfig;
use atrium_vk_icd::{
    vkAllocateCommandBuffers, vkAllocateDescriptorSets, vkAllocateMemory, vkBeginCommandBuffer,
    vkBindBufferMemory, vkBindImageMemory, vkCmdBeginRenderPass, vkCmdBindDescriptorSets,
    vkCmdBindPipeline, vkCmdCopyBufferToImage, vkCmdCopyImageToBuffer, vkCmdDispatch, vkCmdDraw,
    vkCmdEndRenderPass, vkCmdFillBuffer, vkCmdPipelineBarrier, vkCmdSetScissor, vkCmdSetViewport,
    vkCreateBuffer, vkCreateCommandPool, vkCreateComputePipelines, vkCreateDescriptorPool,
    vkCreateDescriptorSetLayout, vkCreateDevice, vkCreateFence, vkCreateFramebuffer,
    vkCreateGraphicsPipelines, vkCreateImage, vkCreateImageView, vkCreateInstance,
    vkCreatePipelineLayout, vkCreateRenderPass, vkCreateSampler, vkDestroyBuffer,
    vkDestroyCommandPool, vkDestroyDescriptorPool, vkDestroyDescriptorSetLayout, vkDestroyDevice,
    vkDestroyFence, vkDestroyFramebuffer, vkDestroyImage, vkDestroyImageView, vkDestroyInstance,
    vkDestroyPipeline, vkDestroyPipelineLayout, vkDestroyRenderPass, vkDestroySampler,
    vkDestroyShaderModule, vkEndCommandBuffer, vkEnumeratePhysicalDevices,
    vkFlushMappedMemoryRanges, vkFreeCommandBuffers, vkFreeMemory, vkGetBufferMemoryRequirements,
    vkGetDeviceQueue, vkGetImageMemoryRequirements, vkInvalidateMappedMemoryRanges, vkMapMemory,
    vkQueueSubmit, vkQueueWaitIdle, vkResetFences, vkUnmapMemory, vkUpdateDescriptorSets,
    vkWaitForFences,
};
use fresco_compute as fc;
use tempfile::TempDir;

use common::{
    EnvLock, VkCommandBuffer, VkDevice, VkInstance, VkPhysicalDevice, VkQueue,
    locate_compile_binary, make_shader_module, tmp_socket,
};

const CLEAR_COLOR: [f32; 4] = [0.00304, 0.2158, 0.2603, 1.0];

struct Phase3gDaemon {
    sock: std::path::PathBuf,
    _cache_dir: TempDir,
    tier2_backend: Arc<Tier2Backend>,
    _server_thread: thread::JoinHandle<()>,
    _env: EnvLock,
}

impl Phase3gDaemon {
    fn start(name: &str, force_backend: Option<&str>) -> Self {
        let sock = tmp_socket(name);
        let _ = std::fs::remove_file(&sock);
        let cache_dir = TempDir::new().unwrap();
        let registry = Arc::new(Tier2Registry::new(LoaderConfig {
            cache_root: cache_dir.path().to_path_buf(),
            abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
            compile_binary: locate_compile_binary(),
        }));
        let tier2_backend = Arc::new(Tier2Backend::new(registry.clone()));
        tier2_backend.set_compute_output_capacity(256 * 1024);
        let backend_for_listener: Arc<dyn Backend> = tier2_backend.clone();
        let listener = Listener::bind(&sock, backend_for_listener)
            .unwrap()
            .with_tier2_registry(registry);
        let server_thread = thread::spawn(move || {
            let _ = listener.accept_loop();
        });
        thread::sleep(Duration::from_millis(50));
        let env = match force_backend {
            Some(b) => EnvLock::set_with_force_backend(&sock, b),
            None => EnvLock::set(&sock),
        };
        Self {
            sock,
            _cache_dir: cache_dir,
            tier2_backend,
            _server_thread: server_thread,
            _env: env,
        }
    }
}

impl Drop for Phase3gDaemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
    }
}

struct BufAlloc {
    buf: u64,
    mem: u64,
    size: u64,
}

struct ImgAlloc {
    img: u64,
    mem: u64,
    view: u64,
}

struct VkCtx {
    instance: VkInstance,
    device: VkDevice,
    queue: VkQueue,
    cmd_pool: u64,
}

impl VkCtx {
    fn new() -> Self {
        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: null create info uses default ICD instance creation.
        unsafe {
            assert_eq!(vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance), 0);
        }
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut()];
        let mut cap: u32 = 1;
        // SAFETY: instance is live and pds has capacity 1.
        unsafe {
            assert_eq!(vkEnumeratePhysicalDevices(instance, &mut cap, pds.as_mut_ptr()), 0);
        }
        assert_eq!(cap, 1);

        let mut device: VkDevice = std::ptr::null_mut();
        // SAFETY: pds[0] is valid.
        unsafe {
            assert_eq!(vkCreateDevice(pds[0], std::ptr::null(), std::ptr::null(), &mut device), 0);
        }
        let mut queue: VkQueue = std::ptr::null_mut();
        // SAFETY: device is valid.
        unsafe {
            vkGetDeviceQueue(device, 0, 0, &mut queue);
        }

        let cp_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let mut cmd_pool: u64 = 0;
        // SAFETY: device and cp_info are valid.
        unsafe {
            assert_eq!(
                vkCreateCommandPool(
                    device,
                    (&cp_info as *const vk::CommandPoolCreateInfo).cast(),
                    std::ptr::null(),
                    &mut cmd_pool,
                ),
                0
            );
        }
        Self { instance, device, queue, cmd_pool }
    }

    fn alloc_buf(&self, size: u64, usage: vk::BufferUsageFlags, initial: Option<&[u8]>) -> BufAlloc {
        let alloc_bytes = size.max(16);
        let bci = vk::BufferCreateInfo::default()
            .size(alloc_bytes)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut buf: u64 = 0;
        // SAFETY: device and bci are valid.
        unsafe {
            assert_eq!(
                vkCreateBuffer(
                    self.device,
                    (&bci as *const vk::BufferCreateInfo).cast(),
                    std::ptr::null(),
                    &mut buf,
                ),
                0
            );
        }
        let mut req = vk::MemoryRequirements::default();
        // SAFETY: buf and device are valid.
        unsafe {
            vkGetBufferMemoryRequirements(self.device, buf, &mut req);
        }
        let mai = vk::MemoryAllocateInfo::default().allocation_size(req.size.max(alloc_bytes));
        let mut mem: u64 = 0;
        // SAFETY: mai and device are valid.
        unsafe {
            assert_eq!(
                vkAllocateMemory(
                    self.device,
                    (&mai as *const vk::MemoryAllocateInfo).cast(),
                    std::ptr::null(),
                    &mut mem,
                ),
                0
            );
            assert_eq!(vkBindBufferMemory(self.device, buf, mem, 0), 0);
        }
        let b = BufAlloc { buf, mem, size: alloc_bytes };
        if let Some(bytes) = initial {
            self.write_buf(&b, bytes);
        }
        b
    }

    fn write_buf(&self, b: &BufAlloc, bytes: &[u8]) {
        assert!(bytes.len() as u64 <= b.size);
        let mut ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: b.mem is bound and host-visible.
        unsafe {
            assert_eq!(vkMapMemory(self.device, b.mem, 0, vk::WHOLE_SIZE, 0, &mut ptr), 0);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let range = vk::MappedMemoryRange::default()
                .memory(vk::DeviceMemory::from_raw(b.mem))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            assert_eq!(
                vkFlushMappedMemoryRanges(
                    self.device,
                    1,
                    (&range as *const vk::MappedMemoryRange).cast(),
                ),
                0
            );
            vkUnmapMemory(self.device, b.mem);
        }
    }

    fn read_buf(&self, b: &BufAlloc, len: usize) -> Vec<u8> {
        assert!(len as u64 <= b.size);
        let mut out = vec![0u8; len];
        let mut ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: b.mem is bound and host-visible.
        unsafe {
            assert_eq!(vkMapMemory(self.device, b.mem, 0, vk::WHOLE_SIZE, 0, &mut ptr), 0);
            let range = vk::MappedMemoryRange::default()
                .memory(vk::DeviceMemory::from_raw(b.mem))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            assert_eq!(
                vkInvalidateMappedMemoryRanges(
                    self.device,
                    1,
                    (&range as *const vk::MappedMemoryRange).cast(),
                ),
                0
            );
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), len);
            vkUnmapMemory(self.device, b.mem);
        }
        out
    }

    fn destroy_buf(&self, b: BufAlloc) {
        // SAFETY: caller ensures buffer is idle.
        unsafe {
            vkDestroyBuffer(self.device, b.buf, std::ptr::null());
            vkFreeMemory(self.device, b.mem, std::ptr::null());
        }
    }

    fn alloc_image_2d(
        &self,
        width: u32,
        height: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
    ) -> ImgAlloc {
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut img: u64 = 0;
        // SAFETY: ici and device are valid.
        unsafe {
            assert_eq!(
                vkCreateImage(
                    self.device,
                    (&ici as *const vk::ImageCreateInfo).cast(),
                    std::ptr::null(),
                    &mut img,
                ),
                0
            );
        }
        let mut req = vk::MemoryRequirements::default();
        // SAFETY: img and device are valid.
        unsafe {
            vkGetImageMemoryRequirements(self.device, img, &mut req);
        }
        let mai = vk::MemoryAllocateInfo::default().allocation_size(req.size.max(64));
        let mut mem: u64 = 0;
        // SAFETY: mai and device are valid.
        unsafe {
            assert_eq!(
                vkAllocateMemory(
                    self.device,
                    (&mai as *const vk::MemoryAllocateInfo).cast(),
                    std::ptr::null(),
                    &mut mem,
                ),
                0
            );
            assert_eq!(vkBindImageMemory(self.device, img, mem, 0), 0);
        }
        let ivci = vk::ImageViewCreateInfo::default()
            .image(vk::Image::from_raw(img))
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let mut view: u64 = 0;
        // SAFETY: ivci and device are valid.
        unsafe {
            assert_eq!(
                vkCreateImageView(
                    self.device,
                    (&ivci as *const vk::ImageViewCreateInfo).cast(),
                    std::ptr::null(),
                    &mut view,
                ),
                0
            );
        }
        ImgAlloc { img, mem, view }
    }

    fn destroy_img(&self, i: ImgAlloc) {
        // SAFETY: caller ensures image is idle.
        unsafe {
            vkDestroyImageView(self.device, i.view, std::ptr::null());
            vkDestroyImage(self.device, i.img, std::ptr::null());
            vkFreeMemory(self.device, i.mem, std::ptr::null());
        }
    }

    fn create_fence(&self) -> u64 {
        let fci = vk::FenceCreateInfo::default();
        let mut fence: u64 = 0;
        // SAFETY: device and fci are valid.
        unsafe {
            assert_eq!(
                vkCreateFence(
                    self.device,
                    (&fci as *const vk::FenceCreateInfo).cast(),
                    std::ptr::null(),
                    &mut fence,
                ),
                0
            );
        }
        fence
    }

    fn alloc_cmdbuf(&self) -> VkCommandBuffer {
        let ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::CommandPool::from_raw(self.cmd_pool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        // SAFETY: device and ai are valid.
        unsafe {
            assert_eq!(
                vkAllocateCommandBuffers(
                    self.device,
                    (&ai as *const vk::CommandBufferAllocateInfo).cast(),
                    &mut cb,
                ),
                0
            );
        }
        cb
    }

    fn submit_and_wait(&self, cb: VkCommandBuffer, fence: u64) {
        let cbs = [vk::CommandBuffer::from_raw(cb as u64)];
        let submit = vk::SubmitInfo::default().command_buffers(&cbs);
        // SAFETY: queue, submit, and fence handle are valid.
        unsafe {
            assert_eq!(vkResetFences(self.device, 1, &fence), 0);
            assert_eq!(
                vkQueueSubmit(
                    self.queue,
                    1,
                    (&submit as *const vk::SubmitInfo).cast(),
                    fence as usize as *mut c_void,
                ),
                0
            );
            assert_eq!(vkWaitForFences(self.device, 1, &fence, 1, u64::MAX), 0);
            assert_eq!(vkQueueWaitIdle(self.queue), 0);
        }
    }

    fn create_descriptor_set_layout(
        &self,
        bindings: &[vk::DescriptorSetLayoutBinding<'_>],
    ) -> u64 {
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(bindings);
        let mut dsl: u64 = 0;
        // SAFETY: device and dsl_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateDescriptorSetLayout(
                    self.device,
                    (&dsl_ci as *const vk::DescriptorSetLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut dsl,
                ),
                0
            );
        }
        dsl
    }

    fn create_pipeline_layout(&self, dsl: u64) -> u64 {
        let set_layouts = [vk::DescriptorSetLayout::from_raw(dsl)];
        let pl_ci = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
        let mut pl: u64 = 0;
        // SAFETY: device and pl_ci are valid.
        unsafe {
            assert_eq!(
                vkCreatePipelineLayout(
                    self.device,
                    (&pl_ci as *const vk::PipelineLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pl,
                ),
                0
            );
        }
        pl
    }

    fn create_compute_pipeline(&self, spv: &[u8], layout: u64) -> u64 {
        let cs_mod = make_shader_module(self.device, spv);
        let entry = b"main\0";
        let stage = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(vk::ShaderModule::from_raw(cs_mod))
            .name(
                // SAFETY: static NUL-terminated string literal.
                unsafe { std::ffi::CStr::from_ptr(entry.as_ptr().cast::<c_char>()) },
            );
        let cp_ci = vk::ComputePipelineCreateInfo::default()
            .stage(stage)
            .layout(vk::PipelineLayout::from_raw(layout));
        let mut pipe: u64 = 0;
        // SAFETY: device and cp_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateComputePipelines(
                    self.device,
                    0,
                    1,
                    (&cp_ci as *const vk::ComputePipelineCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pipe,
                ),
                0
            );
            vkDestroyShaderModule(self.device, cs_mod, std::ptr::null());
        }
        assert!(pipe != 0);
        pipe
    }

    fn create_srgb_render_pass(&self, format: vk::Format) -> u64 {
        let att = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
        let color_ref = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref)];
        let rp_ci = vk::RenderPassCreateInfo::default()
            .attachments(&att)
            .subpasses(&subpass);
        let mut rp: u64 = 0;
        // SAFETY: device and rp_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateRenderPass(
                    self.device,
                    (&rp_ci as *const vk::RenderPassCreateInfo).cast(),
                    std::ptr::null(),
                    &mut rp,
                ),
                0
            );
        }
        rp
    }

    fn create_framebuffer(&self, rp: u64, view: u64, w: u32, h: u32) -> u64 {
        let atts = [vk::ImageView::from_raw(view)];
        let fb_ci = vk::FramebufferCreateInfo::default()
            .render_pass(vk::RenderPass::from_raw(rp))
            .attachments(&atts)
            .width(w)
            .height(h)
            .layers(1);
        let mut fb: u64 = 0;
        // SAFETY: device and fb_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateFramebuffer(
                    self.device,
                    (&fb_ci as *const vk::FramebufferCreateInfo).cast(),
                    std::ptr::null(),
                    &mut fb,
                ),
                0
            );
        }
        fb
    }

    fn create_graphics_pipeline(
        &self,
        vs_spv: &[u8],
        fs_spv: &[u8],
        layout: u64,
        render_pass: u64,
        extent: vk::Extent2D,
    ) -> u64 {
        let vs_mod = make_shader_module(self.device, vs_spv);
        let fs_mod = make_shader_module(self.device, fs_spv);
        let entry = b"main\0";
        // SAFETY: static NUL-terminated string literal.
        let main_c = unsafe { std::ffi::CStr::from_ptr(entry.as_ptr().cast::<c_char>()) };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vk::ShaderModule::from_raw(vs_mod))
                .name(main_c),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(vk::ShaderModule::from_raw(fs_mod))
                .name(main_c),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewports = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let scissors = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent,
        }];
        let vp_state = vk::PipelineViewportStateCreateInfo::default()
            .viewports(&viewports)
            .scissors(&scissors);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dyn_state = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ZERO)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE)
            .alpha_blend_op(vk::BlendOp::ADD)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
        let gp_ci = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp_state)
            .rasterization_state(&raster)
            .multisample_state(&ms)
            .color_blend_state(&blend)
            .dynamic_state(&dyn_state)
            .layout(vk::PipelineLayout::from_raw(layout))
            .render_pass(vk::RenderPass::from_raw(render_pass))
            .subpass(0);
        let mut pipe: u64 = 0;
        // SAFETY: device and gp_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateGraphicsPipelines(
                    self.device,
                    0,
                    1,
                    (&gp_ci as *const vk::GraphicsPipelineCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pipe,
                ),
                0
            );
            vkDestroyShaderModule(self.device, vs_mod, std::ptr::null());
            vkDestroyShaderModule(self.device, fs_mod, std::ptr::null());
        }
        assert!(pipe != 0);
        pipe
    }

    fn alloc_descriptor_pool(&self, pool_sizes: &[vk::DescriptorPoolSize], max_sets: u32) -> u64 {
        let dp_ci = vk::DescriptorPoolCreateInfo::default()
            .max_sets(max_sets)
            .pool_sizes(pool_sizes);
        let mut pool: u64 = 0;
        // SAFETY: device and dp_ci are valid.
        unsafe {
            assert_eq!(
                vkCreateDescriptorPool(
                    self.device,
                    (&dp_ci as *const vk::DescriptorPoolCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pool,
                ),
                0
            );
        }
        pool
    }

    fn alloc_descriptor_set(&self, pool: u64, dsl: u64) -> u64 {
        let layouts = [vk::DescriptorSetLayout::from_raw(dsl)];
        let ds_ai = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::DescriptorPool::from_raw(pool))
            .set_layouts(&layouts);
        let mut set: u64 = 0;
        // SAFETY: device and ds_ai are valid.
        unsafe {
            assert_eq!(
                vkAllocateDescriptorSets(
                    self.device,
                    (&ds_ai as *const vk::DescriptorSetAllocateInfo).cast(),
                    &mut set,
                ),
                0
            );
        }
        set
    }
}

impl Drop for VkCtx {
    fn drop(&mut self) {
        // SAFETY: test tears down owned resources before dropping VkCtx.
        unsafe {
            vkDestroyCommandPool(self.device, self.cmd_pool, std::ptr::null());
            vkDestroyDevice(self.device, std::ptr::null());
            vkDestroyInstance(self.instance, std::ptr::null());
        }
    }
}

fn upload_texture_2d(
    ctx: &VkCtx,
    fence: u64,
    w: u32,
    h: u32,
    format: vk::Format,
    pixels: &[u8],
) -> (BufAlloc, ImgAlloc) {
    let stage = ctx.alloc_buf(
        pixels.len() as u64,
        vk::BufferUsageFlags::TRANSFER_SRC,
        Some(pixels),
    );
    let img = ctx.alloc_image_2d(
        w,
        h,
        format,
        vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED,
    );
    let cb = ctx.alloc_cmdbuf();
    let begin = vk::CommandBufferBeginInfo::default()
        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    // SAFETY: cb and staging buffer are valid for transfer recording.
    unsafe {
        assert_eq!(
            vkBeginCommandBuffer(cb, (&begin as *const vk::CommandBufferBeginInfo).cast()),
            0
        );
        let region = vk::BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            },
            image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
            image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
        };
        vkCmdCopyBufferToImage(
            cb,
            stage.buf,
            img.img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL.as_raw() as u32,
            1,
            (&region as *const vk::BufferImageCopy).cast(),
        );
        assert_eq!(vkEndCommandBuffer(cb), 0);
    }
    ctx.submit_and_wait(cb, fence);
    // SAFETY: cb belongs to ctx.cmd_pool.
    unsafe {
        vkFreeCommandBuffers(ctx.device, ctx.cmd_pool, 1, &cb);
    }
    (stage, img)
}

fn build_multi_workgroup_probe_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.extension("SPV_KHR_storage_buffer_storage_class");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let v3u = b.type_vector(u32_t, 3);

    let ptr_in_v3u = b.type_pointer(None, StorageClass::Input, v3u);
    let rt_u32 = b.type_runtime_array(u32_t);
    b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rt_u32]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);
    let c_u2 = b.constant_bit32(u32_t, 2);
    let c_u3 = b.constant_bit32(u32_t, 3);
    let c_u4 = b.constant_bit32(u32_t, 4);

    let v_wg = b.variable(ptr_in_v3u, None, StorageClass::Input, None);
    b.decorate(v_wg, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupId)]);
    let v_out = b.variable(ptr_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let wg = b.load(v3u, None, v_wg, None, []).unwrap();
    let wx = b.composite_extract(u32_t, None, wg, [0]).unwrap();
    let wy = b.composite_extract(u32_t, None, wg, [1]).unwrap();
    let wz = b.composite_extract(u32_t, None, wg, [2]).unwrap();

    // flat = (wz * 2 + wy) * 4 + wx; store [wx, wy, wz] at [1 + flat * 3 .. +2]
    let zy = b.i_mul(u32_t, None, wz, c_u2).unwrap();
    let zyy = b.i_add(u32_t, None, zy, wy).unwrap();
    let zyx = b.i_mul(u32_t, None, zyy, c_u4).unwrap();
    let flat = b.i_add(u32_t, None, zyx, wx).unwrap();
    let base3 = b.i_mul(u32_t, None, flat, c_u3).unwrap();
    let i0 = b.i_add(u32_t, None, c_u1, base3).unwrap();
    let i1 = b.i_add(u32_t, None, i0, c_u1).unwrap();
    let i2 = b.i_add(u32_t, None, i0, c_u2).unwrap();

    let p0 = b.access_chain(ptr_ssbo_u32, None, v_out, [c_i0, i0]).unwrap();
    let p1 = b.access_chain(ptr_ssbo_u32, None, v_out, [c_i0, i1]).unwrap();
    let p2 = b.access_chain(ptr_ssbo_u32, None, v_out, [c_i0, i2]).unwrap();
    b.store(p0, wx, None, []).unwrap();
    b.store(p1, wy, None, []).unwrap();
    b.store(p2, wz, None, []).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, main_fn, "main", [v_wg, v_out]);
    b.execution_mode(main_fn, ExecutionMode::LocalSize, [1, 1, 1]);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

/// Vertex shader: reads instanced rectangle from binding 0 (`vec4(x0, y0, w, h)`, `vec4(r, g, b, a)`)
/// using `VertexIndex` + `InstanceIndex`, emits screen-space strip quad & color + UV.
fn build_instanced_textured_quad_vert_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::DrawParameters);
    b.capability(Capability::Shader);
    b.extension("SPV_KHR_storage_buffer_storage_class");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let bool_t = b.type_bool();

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let inst_rec = b.type_struct([v4f, v4f]);
    b.member_decorate(inst_rec, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(inst_rec, 1, Decoration::Offset, [Operand::LiteralBit32(16)]);
    let ptr_ssbo_rec = b.type_pointer(None, StorageClass::StorageBuffer, inst_rec);
    b.decorate(ptr_ssbo_rec, Decoration::ArrayStride, [Operand::LiteralBit32(32)]);
    let rt_rec = b.type_runtime_array(inst_rec);
    b.decorate(rt_rec, Decoration::ArrayStride, [Operand::LiteralBit32(32)]);
    let ssbo_st = b.type_struct([rt_rec]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_v4 = b.type_pointer(None, StorageClass::StorageBuffer, v4f);

    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let ptr_out_v2 = b.type_pointer(None, StorageClass::Output, v2f);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u0 = b.constant_bit32(u32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);
    let c_u2 = b.constant_bit32(u32_t, 2);
    let c_f0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c_f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c_f2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let c_f16 = b.constant_bit32(f32_t, 16.0f32.to_bits());
    let c_v2_16 = b.constant_composite(v2f, [c_f16, c_f16]);
    let c_v2_1 = b.constant_composite(v2f, [c_f1, c_f1]);

    let gl_inst_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_inst_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
    let gl_base_inst = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_inst, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseInstance)]);
    let gl_vert_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_vert_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let gl_base_vert = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_vert, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseVertex)]);

    let instances = b.variable(ptr_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(instances, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let gl_pos = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(gl_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    let out_uv = b.variable(ptr_out_v2, None, StorageClass::Output, None);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let iid = b.load(i32_t, None, gl_inst_idx, None, []).unwrap();
    let biid = b.load(i32_t, None, gl_base_inst, None, []).unwrap();
    let idiff = b.i_sub(i32_t, None, iid, biid).unwrap();
    let irel = b.bitcast(u32_t, None, idiff).unwrap();
    let rec_ptr = b.access_chain(ptr_ssbo_rec, None, instances, [c_i0, irel]).unwrap();
    let p_rect = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u0]).unwrap();
    let p_col = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u1]).unwrap();
    let rect = b.load(v4f, None, p_rect, None, []).unwrap();
    let col = b.load(v4f, None, p_col, None, []).unwrap();

    let vid = b.load(i32_t, None, gl_vert_idx, None, []).unwrap();
    let bvid = b.load(i32_t, None, gl_base_vert, None, []).unwrap();
    let vdiff = b.i_sub(i32_t, None, vid, bvid).unwrap();
    let vrel = b.bitcast(u32_t, None, vdiff).unwrap();
    let bit0 = b.bitwise_and(u32_t, None, vrel, c_u1).unwrap();
    let bit1 = b.bitwise_and(u32_t, None, vrel, c_u2).unwrap();
    let b0 = b.i_not_equal(bool_t, None, bit0, c_u0).unwrap();
    let b1 = b.i_not_equal(bool_t, None, bit1, c_u0).unwrap();
    let ux = b.select(f32_t, None, b0, c_f1, c_f0).unwrap();
    let uy = b.select(f32_t, None, b1, c_f1, c_f0).unwrap();
    let unit = b.composite_construct(v2f, None, [ux, uy]).unwrap();

    let xy = b.vector_shuffle(v2f, None, rect, rect, [0, 1]).unwrap();
    let wh = b.vector_shuffle(v2f, None, rect, rect, [2, 3]).unwrap();
    let scaled_wh = b.f_mul(v2f, None, unit, wh).unwrap();
    let pos = b.f_add(v2f, None, xy, scaled_wh).unwrap();
    let norm = b.f_div(v2f, None, pos, c_v2_16).unwrap();
    let doubled = b.vector_times_scalar(v2f, None, norm, c_f2).unwrap();
    let clip = b.f_sub(v2f, None, doubled, c_v2_1).unwrap();
    let cx = b.composite_extract(f32_t, None, clip, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, clip, [1]).unwrap();
    let out_pos = b.composite_construct(v4f, None, [cx, cy, c_f0, c_f1]).unwrap();

    b.store(gl_pos, out_pos, None, []).unwrap();
    b.store(out_uv, unit, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        main_fn,
        "main",
        [instances, gl_pos, out_uv, out_col, gl_vert_idx, gl_base_vert, gl_inst_idx, gl_base_inst],
    );
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_textured_tint_frag_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
        ImageFormat, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let ptr_in_v2 = b.type_pointer(None, StorageClass::Input, v2f);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_img_t = b.type_sampled_image(img_t);
    let ptr_uni_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_img_t);

    let in_uv = b.variable(ptr_in_v2, None, StorageClass::Input, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let in_col = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    let tex = b.variable(ptr_uni_samp, None, StorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding, [Operand::LiteralBit32(1)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let tint = b.load(v4f, None, in_col, None, []).unwrap();
    let samp = b.load(samp_img_t, None, tex, None, []).unwrap();
    let texel = b.image_sample_implicit_lod(v4f, None, samp, uv, None, []).unwrap();
    let fin = b.f_mul(v4f, None, texel, tint).unwrap();
    b.store(out_col, fin, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main_fn, "main", [tex, out_col, in_uv, in_col]);
    b.execution_mode(main_fn, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_pipe_glyph_run_vert_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::DrawParameters);
    b.capability(Capability::Shader);
    b.extension("SPV_KHR_storage_buffer_storage_class");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let bool_t = b.type_bool();

    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let inst_rec = b.type_struct([v4f, v4f, v4f]);
    b.member_decorate(inst_rec, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    b.member_decorate(inst_rec, 1, Decoration::Offset, [Operand::LiteralBit32(16)]);
    b.member_decorate(inst_rec, 2, Decoration::Offset, [Operand::LiteralBit32(32)]);
    let ptr_ssbo_rec = b.type_pointer(None, StorageClass::StorageBuffer, inst_rec);
    b.decorate(ptr_ssbo_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let rt_rec = b.type_runtime_array(inst_rec);
    b.decorate(rt_rec, Decoration::ArrayStride, [Operand::LiteralBit32(48)]);
    let ssbo_st = b.type_struct([rt_rec]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo_st = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_v4 = b.type_pointer(None, StorageClass::StorageBuffer, v4f);

    let screen_st = b.type_struct([v2f]);
    b.decorate(screen_st, Decoration::Block, []);
    b.member_decorate(screen_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_uni_st = b.type_pointer(None, StorageClass::Uniform, screen_st);
    let ptr_uni_v2 = b.type_pointer(None, StorageClass::Uniform, v2f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let ptr_out_v2 = b.type_pointer(None, StorageClass::Output, v2f);

    let c_i0 = b.constant_bit32(i32_t, 0);
    let c_u0 = b.constant_bit32(u32_t, 0);
    let c_u1 = b.constant_bit32(u32_t, 1);
    let c_u2 = b.constant_bit32(u32_t, 2);
    let c_f0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let c_f1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c_f2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let c_v2_1 = b.constant_composite(v2f, [c_f1, c_f1]);

    let gl_inst_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_inst_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
    let gl_base_inst = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_inst, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseInstance)]);
    let gl_vert_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_vert_idx, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let gl_base_vert = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(gl_base_vert, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::BaseVertex)]);

    let instances = b.variable(ptr_ssbo_st, None, StorageClass::StorageBuffer, None);
    b.decorate(instances, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(instances, Decoration::NonWritable, []);

    let screen = b.variable(ptr_uni_st, None, StorageClass::Uniform, None);
    b.decorate(screen, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(screen, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let gl_pos = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(gl_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    let out_uv = b.variable(ptr_out_v2, None, StorageClass::Output, None);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();

    let iid = b.load(i32_t, None, gl_inst_idx, None, []).unwrap();
    let biid = b.load(i32_t, None, gl_base_inst, None, []).unwrap();
    let idiff = b.i_sub(i32_t, None, iid, biid).unwrap();
    let irel = b.bitcast(u32_t, None, idiff).unwrap();
    let rec_ptr = b.access_chain(ptr_ssbo_rec, None, instances, [c_i0, irel]).unwrap();
    let p_dst = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u0]).unwrap();
    let p_src = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u1]).unwrap();
    let p_col = b.access_chain(ptr_ssbo_v4, None, rec_ptr, [c_u2]).unwrap();
    let dst_rect = b.load(v4f, None, p_dst, None, []).unwrap();
    let src_rect = b.load(v4f, None, p_src, None, []).unwrap();
    let col = b.load(v4f, None, p_col, None, []).unwrap();

    let vid = b.load(i32_t, None, gl_vert_idx, None, []).unwrap();
    let bvid = b.load(i32_t, None, gl_base_vert, None, []).unwrap();
    let vdiff = b.i_sub(i32_t, None, vid, bvid).unwrap();
    let vrel = b.bitcast(u32_t, None, vdiff).unwrap();
    let bit0 = b.bitwise_and(u32_t, None, vrel, c_u1).unwrap();
    let bit1 = b.bitwise_and(u32_t, None, vrel, c_u2).unwrap();
    let b0 = b.i_not_equal(bool_t, None, bit0, c_u0).unwrap();
    let b1 = b.i_not_equal(bool_t, None, bit1, c_u0).unwrap();
    let ux = b.select(f32_t, None, b0, c_f1, c_f0).unwrap();
    let uy = b.select(f32_t, None, b1, c_f1, c_f0).unwrap();
    let unit = b.composite_construct(v2f, None, [ux, uy]).unwrap();

    let dst_xy = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [0, 1]).unwrap();
    let dst_wh = b.vector_shuffle(v2f, None, dst_rect, dst_rect, [2, 3]).unwrap();
    let dst_off = b.f_mul(v2f, None, unit, dst_wh).unwrap();
    let pos = b.f_add(v2f, None, dst_xy, dst_off).unwrap();

    let p_screen = b.access_chain(ptr_uni_v2, None, screen, [c_i0]).unwrap();
    let sz = b.load(v2f, None, p_screen, None, []).unwrap();
    let norm = b.f_div(v2f, None, pos, sz).unwrap();
    let scaled = b.vector_times_scalar(v2f, None, norm, c_f2).unwrap();
    let clip = b.f_sub(v2f, None, scaled, c_v2_1).unwrap();
    let cx = b.composite_extract(f32_t, None, clip, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, clip, [1]).unwrap();
    let out_pos = b.composite_construct(v4f, None, [cx, cy, c_f0, c_f1]).unwrap();

    let uv0 = b.vector_shuffle(v2f, None, src_rect, src_rect, [0, 1]).unwrap();
    let uv1 = b.vector_shuffle(v2f, None, src_rect, src_rect, [2, 3]).unwrap();
    let uv_span = b.f_sub(v2f, None, uv1, uv0).unwrap();
    let uv_off = b.f_mul(v2f, None, uv_span, unit).unwrap();
    let uv = b.f_add(v2f, None, uv0, uv_off).unwrap();

    b.store(gl_pos, out_pos, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        main_fn,
        "main",
        [instances, screen, gl_pos, out_uv, out_col, gl_vert_idx, gl_base_vert, gl_inst_idx, gl_base_inst],
    );
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn build_pipe_glyph_run_frag_spv() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::{Builder, Operand};
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
        ImageFormat, MemoryModel, StorageClass,
    };

    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let fn_void = b.type_function(void, []);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let ptr_in_v2 = b.type_pointer(None, StorageClass::Input, v2f);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_img_t = b.type_sampled_image(img_t);
    let ptr_uni_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_img_t);

    let in_uv = b.variable(ptr_in_v2, None, StorageClass::Input, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let in_col = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    let atlas = b.variable(ptr_uni_samp, None, StorageClass::UniformConstant, None);
    b.decorate(atlas, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(atlas, Decoration::Binding, [Operand::LiteralBit32(2)]);
    let out_col = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let main_fn = b.begin_function(void, None, FunctionControl::NONE, fn_void).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let samp = b.load(samp_img_t, None, atlas, None, []).unwrap();
    let sampled = b.image_sample_implicit_lod(v4f, None, samp, uv, None, []).unwrap();
    let cov = b.composite_extract(f32_t, None, sampled, [0]).unwrap();
    let r = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let g = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let bl = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let a = b.composite_extract(f32_t, None, col, [3]).unwrap();
    let out_a = b.f_mul(f32_t, None, a, cov).unwrap();
    let fin = b.composite_construct(v4f, None, [r, g, bl, out_a]).unwrap();
    b.store(out_col, fin, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::Fragment, main_fn, "main", [atlas, out_col, in_uv, in_col]);
    b.execution_mode(main_fn, ExecutionMode::OriginUpperLeft, []);
    b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
}

fn srgb_encode(v: f32) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0 + 0.5) as u8
}

fn bundles_root() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("ATRIUM_BUNDLES_DIR") {
        let path = std::path::PathBuf::from(p);
        if path.exists() {
            return path;
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../bundles")
}

#[test]
fn phase3g_multi_workgroup_compute_end_to_end() {
    let daemon = Phase3gDaemon::start("phase3g_multi_wg", None);
    let ctx = VkCtx::new();
    let fence = ctx.create_fence();

    let spv = build_multi_workgroup_probe_spv();
    let b_out = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::COMPUTE)];
    let dsl = ctx.create_descriptor_set_layout(&b_out);
    let pl = ctx.create_pipeline_layout(dsl);
    let pipe = ctx.create_compute_pipeline(&spv, pl);
    let pool = ctx.alloc_descriptor_pool(
        &[vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 1,
        }],
        1,
    );
    let set = ctx.alloc_descriptor_set(pool, dsl);

    // 1 leading canary + (4*2*2 = 16)*3 = 48 words + 1 trailing canary = 50 u32s.
    let sentinel = 0xDEAD_BEEF_u32;
    let init: Vec<u8> = vec![sentinel; 50].into_iter().flat_map(u32::to_le_bytes).collect();
    let ssbo = ctx.alloc_buf(init.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&init));
    let info = [vk::DescriptorBufferInfo {
        buffer: vk::Buffer::from_raw(ssbo.buf),
        offset: 0,
        range: vk::WHOLE_SIZE,
    }];
    let w = [vk::WriteDescriptorSet::default()
        .dst_set(vk::DescriptorSet::from_raw(set))
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .buffer_info(&info)];
    // SAFETY: valid descriptors and buffer info.
    unsafe {
        vkUpdateDescriptorSets(ctx.device, 1, w.as_ptr().cast(), 0, std::ptr::null());
    }

    for &(gx, gy, gz) in &[(3u32, 2u32, 1u32), (4, 1, 2)] {
        ctx.write_buf(&ssbo, &init);
        let cb = ctx.alloc_cmdbuf();
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        // SAFETY: recording valid compute dispatch command buffer.
        unsafe {
            assert_eq!(vkBeginCommandBuffer(cb, (&begin as *const vk::CommandBufferBeginInfo).cast()), 0);
            vkCmdBindPipeline(cb, vk::PipelineBindPoint::COMPUTE.as_raw() as u32, pipe);
            vkCmdBindDescriptorSets(
                cb,
                vk::PipelineBindPoint::COMPUTE.as_raw() as u32,
                pl,
                0,
                1,
                &set,
                0,
                std::ptr::null(),
            );
            vkCmdDispatch(cb, gx, gy, gz);
            assert_eq!(vkEndCommandBuffer(cb), 0);
        }
        ctx.submit_and_wait(cb, fence);
        // SAFETY: cb is idle and owned by ctx.cmd_pool.
        unsafe {
            vkFreeCommandBuffers(ctx.device, ctx.cmd_pool, 1, &cb);
        }

        let got_bytes = ctx.read_buf(&ssbo, init.len());
        let got: Vec<u32> = got_bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(got[0], sentinel, "leading canary corrupted for ({gx},{gy},{gz})");
        assert_eq!(got[49], sentinel, "trailing canary corrupted for ({gx},{gy},{gz})");
        for wz in 0..2u32 {
            for wy in 0..2u32 {
                for wx in 0..4u32 {
                    let flat = ((wz * 2 + wy) * 4 + wx) as usize;
                    let expected = if wx < gx && wy < gy && wz < gz {
                        [wx, wy, wz]
                    } else {
                        [sentinel, sentinel, sentinel]
                    };
                    assert_eq!(
                        &got[1 + flat * 3..1 + (flat + 1) * 3],
                        &expected,
                        "workgroup ({wx},{wy},{wz}) mismatch for grid ({gx},{gy},{gz})"
                    );
                }
            }
        }
    }

    assert_eq!(daemon.tier2_backend.cs_invocation_count(), 6 + 8);

    ctx.destroy_buf(ssbo);
    // SAFETY: teardown of owned Vulkan objects after wait idle.
    unsafe {
        vkDestroyFence(ctx.device, fence, std::ptr::null());
        vkDestroyDescriptorPool(ctx.device, pool, std::ptr::null());
        vkDestroyPipeline(ctx.device, pipe, std::ptr::null());
        vkDestroyPipelineLayout(ctx.device, pl, std::ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, dsl, std::ptr::null());
    }
}

#[test]
fn phase3g_vulkan_primitives_and_transfers() {
    let daemon = Phase3gDaemon::start("phase3g_prims", None);
    let ctx = VkCtx::new();
    let fence = ctx.create_fence();

    let (w, h) = (16u32, 16u32);
    // 2x2 sRGB texture: top half white [255,255,255,255], bottom half pure red [255,0,0,255].
    let tex_pixels: [u8; 16] = [
        255, 255, 255, 255, 255, 255, 255, 255,
        255,   0,   0, 255, 255,   0,   0, 255,
    ];
    let (tex_stage, tex_img) = upload_texture_2d(
        &ctx,
        fence,
        2,
        2,
        vk::Format::R8G8B8A8_SRGB,
        &tex_pixels,
    );

    let sci = vk::SamplerCreateInfo::default()
        .mag_filter(vk::Filter::NEAREST)
        .min_filter(vk::Filter::NEAREST)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
    let mut sampler: u64 = 0;
    // SAFETY: device and sci are valid.
    unsafe {
        assert_eq!(vkCreateSampler(ctx.device, (&sci as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut sampler), 0);
    }

    // Two instances via SSBO vertex fetch:
    // inst 0: [2, 2, 12, 12], tint = [1, 1, 1, 1] (opaque sampled white/red; clipped by scissor x:[4..12))
    // inst 1: [4, 2, 8, 12], tint = [0, 0, 1, 0.5] (50% linear alpha overlay)
    let mut inst_bytes = Vec::with_capacity(64);
    for v in [
        2.0f32, 2.0, 12.0, 12.0, 1.0, 1.0, 1.0, 1.0,
        4.0, 2.0, 8.0, 12.0, 0.0, 0.0, 1.0, 0.5,
    ] {
        inst_bytes.extend_from_slice(&v.to_le_bytes());
    }
    let inst_buf = ctx.alloc_buf(64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&inst_bytes));

    let fb_img = ctx.alloc_image_2d(
        w,
        h,
        vk::Format::B8G8R8A8_SRGB,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
    );
    let readback = ctx.alloc_buf((w * h * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST, None);
    let rp = ctx.create_srgb_render_pass(vk::Format::B8G8R8A8_SRGB);
    let fb = ctx.create_framebuffer(rp, fb_img.view, w, h);

    let dsl = ctx.create_descriptor_set_layout(&[
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ]);
    let pl = ctx.create_pipeline_layout(dsl);
    let vs = build_instanced_textured_quad_vert_spv();
    let fs = build_textured_tint_frag_spv();
    let pipe = ctx.create_graphics_pipeline(&vs, &fs, pl, rp, vk::Extent2D { width: w, height: h });

    let pool = ctx.alloc_descriptor_pool(
        &[
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 1 },
        ],
        1,
    );
    let set = ctx.alloc_descriptor_set(pool, dsl);
    let bi = [vk::DescriptorBufferInfo {
        buffer: vk::Buffer::from_raw(inst_buf.buf),
        offset: 0,
        range: vk::WHOLE_SIZE,
    }];
    let ii = [vk::DescriptorImageInfo {
        sampler: vk::Sampler::from_raw(sampler),
        image_view: vk::ImageView::from_raw(tex_img.view),
        image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    }];
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(vk::DescriptorSet::from_raw(set))
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&bi),
        vk::WriteDescriptorSet::default()
            .dst_set(vk::DescriptorSet::from_raw(set))
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(&ii),
    ];
    // SAFETY: descriptor writes are valid.
    unsafe {
        vkUpdateDescriptorSets(ctx.device, writes.len() as u32, writes.as_ptr().cast(), 0, std::ptr::null());
    }

    let cb = ctx.alloc_cmdbuf();
    let begin = vk::CommandBufferBeginInfo::default()
        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    let clear = vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.25, 0.5, 1.0] } };
    let rpb = vk::RenderPassBeginInfo::default()
        .render_pass(vk::RenderPass::from_raw(rp))
        .framebuffer(vk::Framebuffer::from_raw(fb))
        .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: w, height: h } })
        .clear_values(std::slice::from_ref(&clear));
    let vp = vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: h as f32, min_depth: 0.0, max_depth: 1.0 };
    // Tight scissor clips x outside [4..12) and y outside [4..12).
    let sc = vk::Rect2D { offset: vk::Offset2D { x: 4, y: 4 }, extent: vk::Extent2D { width: 8, height: 8 } };
    let copy_region = vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
        image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
    };
    // SAFETY: valid render pass, dynamic state, instanced draw, and copy readback.
    unsafe {
        assert_eq!(vkBeginCommandBuffer(cb, (&begin as *const vk::CommandBufferBeginInfo).cast()), 0);
        vkCmdBeginRenderPass(cb, (&rpb as *const vk::RenderPassBeginInfo).cast(), 0);
        vkCmdBindPipeline(cb, vk::PipelineBindPoint::GRAPHICS.as_raw() as u32, pipe);
        vkCmdBindDescriptorSets(
            cb,
            vk::PipelineBindPoint::GRAPHICS.as_raw() as u32,
            pl,
            0,
            1,
            &set,
            0,
            std::ptr::null(),
        );
        vkCmdSetViewport(cb, 0, 1, &vp);
        vkCmdSetScissor(cb, 0, 1, &sc);
        vkCmdDraw(cb, 4, 2, 0, 0);
        vkCmdEndRenderPass(cb);
        vkCmdCopyImageToBuffer(
            cb,
            fb_img.img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL.as_raw() as u32,
            readback.buf,
            1,
            (&copy_region as *const vk::BufferImageCopy).cast(),
        );
        assert_eq!(vkEndCommandBuffer(cb), 0);
    }
    ctx.submit_and_wait(cb, fence);
    // SAFETY: cb is idle.
    unsafe {
        vkFreeCommandBuffers(ctx.device, ctx.cmd_pool, 1, &cb);
    }

    let bgra = ctx.read_buf(&readback, (w * h * 4) as usize);
    let px = |x: u32, y: u32| -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [bgra[i], bgra[i + 1], bgra[i + 2], bgra[i + 3]]
    };

    // BGRA sRGB clear outside scissor [x=2, y=6] -> linear [R=0.0, G=0.25, B=0.5, A=1.0]
    let clear_expected = [srgb_encode(0.5), srgb_encode(0.25), srgb_encode(0.0), 255];
    assert_eq!(px(2, 6), clear_expected, "scissor failed to preserve clear outside x=4");
    assert_eq!(px(6, 2), clear_expected, "scissor failed to preserve clear outside y=4");

    // Inside scissor top half (y=5): texel=white [1,1,1] + inst1 overlay [0,0,1]*0.5 -> linear [0.5, 0.5, 0.5] before tint?
    // Wait: inst1 samples texel [1,1,1] * [0,0,1] = [0,0,1] at a=0.5 over inst0 [1,1,1] -> linear RGB=[0.5, 0.5, 1.0]!
    let top = px(6, 5);
    assert!(top[0] >= 250 && (top[1].abs_diff(srgb_encode(0.5)) <= 2) && (top[2].abs_diff(srgb_encode(0.5)) <= 2),
        "unexpected top blended texel {top:?}");

    // Bottom half (y=10): inst0 texel=red [1,0,0]; inst1 samples red*[0,0,1]=[0,0,0] at a=0.5 over [1,0,0] -> linear [0.5,0,0]!
    let bot = px(6, 10);
    assert!(bot[0] <= 2 && bot[1] <= 2 && bot[2].abs_diff(srgb_encode(0.5)) <= 2,
        "unexpected bottom blended texel {bot:?}");

    assert_eq!(daemon.tier2_backend.draw_count(), 1);
    assert_eq!(daemon.tier2_backend.submission_count(), 2);

    ctx.destroy_buf(readback);
    ctx.destroy_buf(inst_buf);
    ctx.destroy_buf(tex_stage);
    ctx.destroy_img(tex_img);
    ctx.destroy_img(fb_img);
    // SAFETY: teardown of owned Vulkan objects.
    unsafe {
        vkDestroyFence(ctx.device, fence, std::ptr::null());
        vkDestroySampler(ctx.device, sampler, std::ptr::null());
        vkDestroyDescriptorPool(ctx.device, pool, std::ptr::null());
        vkDestroyPipeline(ctx.device, pipe, std::ptr::null());
        vkDestroyPipelineLayout(ctx.device, pl, std::ptr::null());
        vkDestroyDescriptorSetLayout(ctx.device, dsl, std::ptr::null());
        vkDestroyFramebuffer(ctx.device, fb, std::ptr::null());
        vkDestroyRenderPass(ctx.device, rp, std::ptr::null());
    }
}

#[test]
fn phase3g_fresco_four_pipelines_match_reference() {
    let bundles = bundles_root();
    let core = bundles.join("atrium-core");
    let text = bundles.join("atrium-text");
    let rect_comp_p = core.join("compute/op_rectangle.comp.spv");
    let rect_vs_p = core.join("pipelines/pipe_rectangle.vert.spv");
    let rect_fs_p = core.join("pipelines/pipe_rectangle.frag.spv");
    let path_comp_p = core.join("compute/op_path.comp.spv");
    let path_vs_p = core.join("pipelines/pipe_path.vert.spv");
    let path_fs_p = core.join("pipelines/pipe_path.frag.spv");
    let tex_comp_p = core.join("compute/op_texture.comp.spv");
    let tex_vs_p = core.join("pipelines/pipe_texture.vert.spv");
    let tex_fs_p = core.join("pipelines/pipe_texture.frag.spv");
    let glyph_comp_p = text.join("compute/op_glyph_run.comp.spv");

    for p in [
        &rect_comp_p, &rect_vs_p, &rect_fs_p,
        &path_comp_p, &path_vs_p, &path_fs_p,
        &tex_comp_p, &tex_vs_p, &tex_fs_p,
        &glyph_comp_p,
    ] {
        assert!(p.exists(), "missing required bundle SPIR-V: {}", p.display());
    }

    // Use cranelift for bundle compute shaders until bespoke supports all Bitcast cases cleanly.
    let daemon = Phase3gDaemon::start("phase3g_fresco4", Some("cranelift"));
    let ctx = VkCtx::new();
    let fence = ctx.create_fence();

    let (w, h) = (72u32, 40u32);
    // Deterministic 4-pipeline Fresco scene: rectangles, paths, sRGB texture quad, R8 glyph run.
    let mut rgba_tex = vec![0u8; 4 * 4 * 4];
    for y in 0..4u32 {
        for x in 0..4u32 {
            let idx = ((y * 4 + x) * 4) as usize;
            rgba_tex[idx] = if (x + y) % 2 == 0 { 220 } else { 40 };
            rgba_tex[idx + 1] = 160;
            rgba_tex[idx + 2] = 60 + x as u8 * 40;
            rgba_tex[idx + 3] = 255;
        }
    }
    let mut glyph_atlas = vec![0u8; 8 * 8];
    for y in 1..7u32 {
        for x in 2..6u32 {
            glyph_atlas[(y * 8 + x) as usize] = 255;
        }
    }
    let scene = fc::Scene {
        rects: vec![
            fc::Rect { position: [4.0, 4.0], size: [24.0, 14.0], color: [0.85, 0.25, 0.2, 1.0], radius: 6.0 },
            fc::Rect { position: [12.0, 10.0], size: [22.0, 14.0], color: [0.15, 0.45, 0.9, 0.65], radius: 0.0 },
        ],
        paths: vec![
            fc::Path { model: [20.0, 30.0, 14.0, 2.5], angle: 0.35, color: [0.95, 0.8, 0.15, 1.0] },
        ],
        textures: vec![
            fc::Texture { width: 4, height: 4, format: fc::TexFormat::Rgba8Srgb, data: rgba_tex.clone() },
            fc::Texture { width: 8, height: 8, format: fc::TexFormat::R8, data: glyph_atlas.clone() },
        ],
        texture_batches: vec![
            fc::TextureBatch { texture: 0, quads: vec![[38.0, 5.0, 14.0, 14.0]] },
        ],
        glyph_batches: vec![
            fc::GlyphBatch {
                atlas: 1,
                runs: vec![fc::GlyphRun {
                    origin: [40.0, 30.0],
                    color: [1.0, 1.0, 1.0, 1.0],
                    turn: None,
                    glyphs: vec![
                        fc::Glyph { d_offset: [0.0, 0.0], atlas_uv: [0.0, 0.0, 8.0, 8.0], bearing: [0.0, 8.0] },
                        fc::Glyph { d_offset: [10.0, 0.0], atlas_uv: [0.0, 0.0, 8.0, 8.0], bearing: [0.0, 8.0] },
                    ],
                }],
            },
        ],
        fills: Vec::new(),
    };

    let (tex_stage, tex_img) = upload_texture_2d(&ctx, fence, 4, 4, vk::Format::R8G8B8A8_SRGB, &rgba_tex);
    let (atlas_stage, atlas_img) = upload_texture_2d(&ctx, fence, 8, 8, vk::Format::R8_UNORM, &glyph_atlas);

    let sci = vk::SamplerCreateInfo::default()
        .mag_filter(vk::Filter::LINEAR)
        .min_filter(vk::Filter::LINEAR)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE);
    let mut sampler: u64 = 0;
    // SAFETY: valid device and sampler info.
    unsafe {
        assert_eq!(vkCreateSampler(ctx.device, (&sci as *const vk::SamplerCreateInfo).cast(), std::ptr::null(), &mut sampler), 0);
    }

    let fb_img = ctx.alloc_image_2d(
        w,
        h,
        vk::Format::B8G8R8A8_SRGB,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
    );
    let readback = ctx.alloc_buf((w * h * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST, None);
    let rp = ctx.create_srgb_render_pass(vk::Format::B8G8R8A8_SRGB);
    let fb = ctx.create_framebuffer(rp, fb_img.view, w, h);

    // Descriptor layouts matching the 4 bundles.
    let ssbo_c3_dsl = ctx.create_descriptor_set_layout(&[0u32, 1, 2].map(|binding| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(binding)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
    }));
    let ssbo_c4_dsl = ctx.create_descriptor_set_layout(&[0u32, 1, 2, 3].map(|binding| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(binding)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
    }));
    let rp_ssbo_ubo_dsl = ctx.create_descriptor_set_layout(&[
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
    ]);
    let rp_tex_dsl = ctx.create_descriptor_set_layout(&[
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ]);

    let c3_pl = ctx.create_pipeline_layout(ssbo_c3_dsl);
    let c4_pl = ctx.create_pipeline_layout(ssbo_c4_dsl);
    let r2_pl = ctx.create_pipeline_layout(rp_ssbo_ubo_dsl);
    let r3_pl = ctx.create_pipeline_layout(rp_tex_dsl);

    let ext = vk::Extent2D { width: w, height: h };
    let glyph_vs = std::fs::read(text.join("pipelines/pipe_glyph_run.vert.spv"))
        .unwrap_or_else(|_| build_pipe_glyph_run_vert_spv());
    let glyph_fs = std::fs::read(text.join("pipelines/pipe_glyph_run.frag.spv"))
        .unwrap_or_else(|_| build_pipe_glyph_run_frag_spv());

    let rect_cp = ctx.create_compute_pipeline(&std::fs::read(&rect_comp_p).unwrap(), c3_pl);
    let path_cp = ctx.create_compute_pipeline(&std::fs::read(&path_comp_p).unwrap(), c3_pl);
    let tex_cp = ctx.create_compute_pipeline(&std::fs::read(&tex_comp_p).unwrap(), c3_pl);
    let glyph_cp = ctx.create_compute_pipeline(&std::fs::read(&glyph_comp_p).unwrap(), c4_pl);

    let rect_gp = ctx.create_graphics_pipeline(
        &std::fs::read(&rect_vs_p).unwrap(), &std::fs::read(&rect_fs_p).unwrap(), r2_pl, rp, ext,
    );
    let path_gp = ctx.create_graphics_pipeline(
        &std::fs::read(&path_vs_p).unwrap(), &std::fs::read(&path_fs_p).unwrap(), r2_pl, rp, ext,
    );
    let tex_gp = ctx.create_graphics_pipeline(
        &std::fs::read(&tex_vs_p).unwrap(), &std::fs::read(&tex_fs_p).unwrap(), r3_pl, rp, ext,
    );
    let glyph_gp = ctx.create_graphics_pipeline(&glyph_vs, &glyph_fs, r3_pl, rp, ext);

    // Pack buffers for each of the 4 ops.
    let mut screen_bytes = Vec::with_capacity(16);
    for f in [w as f32, h as f32, 0.0, 0.0] {
        screen_bytes.extend_from_slice(&f.to_le_bytes());
    }
    let screen_ubo = ctx.alloc_buf(16, vk::BufferUsageFlags::UNIFORM_BUFFER, Some(&screen_bytes));

    let pack_header = |n: u32| -> Vec<u8> {
        [n, 0, 0, 0].into_iter().flat_map(u32::to_le_bytes).collect()
    };

    let mut rect_scene = pack_header(scene.rects.len() as u32);
    for r in &scene.rects {
        for f in [
            r.position[0], r.position[1], r.size[0], r.size[1],
            r.color[0], r.color[1], r.color[2], r.color[3],
            r.radius, 0.0, 0.0, 0.0,
        ] {
            rect_scene.extend_from_slice(&f.to_le_bytes());
        }
    }
    let rect_sb = ctx.alloc_buf(rect_scene.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&rect_scene));
    let rect_ib = ctx.alloc_buf(2 * 48, vk::BufferUsageFlags::STORAGE_BUFFER, None);
    let rect_cb = ctx.alloc_buf(16, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, None);

    let mut path_scene = pack_header(scene.paths.len() as u32);
    for p in &scene.paths {
        for f in [
            p.model[0], p.model[1], p.model[2], p.model[3],
            p.angle, 0.0, 0.0, 0.0,
            p.color[0], p.color[1], p.color[2], p.color[3],
        ] {
            path_scene.extend_from_slice(&f.to_le_bytes());
        }
    }
    let path_sb = ctx.alloc_buf(path_scene.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&path_scene));
    let path_ib = ctx.alloc_buf(48, vk::BufferUsageFlags::STORAGE_BUFFER, None);
    let path_cb = ctx.alloc_buf(16, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, None);

    let mut tex_scene = pack_header(1);
    for f in scene.texture_batches[0].quads[0] {
        tex_scene.extend_from_slice(&f.to_le_bytes());
    }
    let tex_sb = ctx.alloc_buf(tex_scene.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&tex_scene));
    let tex_ib = ctx.alloc_buf(16, vk::BufferUsageFlags::STORAGE_BUFFER, None);
    let tex_cb = ctx.alloc_buf(16, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, None);

    let run = &scene.glyph_batches[0].runs[0];
    let mut glyph_scene = pack_header(1);
    for f in [
        run.origin[0], run.origin[1], 0.0, 0.0,
        8.0, 8.0, 0.0, 0.0,
        run.color[0], run.color[1], run.color[2], run.color[3],
    ] {
        glyph_scene.extend_from_slice(&f.to_le_bytes());
    }
    for i in [run.glyphs.len() as i32, 0, 0, 0] {
        glyph_scene.extend_from_slice(&i.to_le_bytes());
    }
    let mut glyph_data = Vec::new();
    for g in &run.glyphs {
        for f in [
            g.d_offset[0], g.d_offset[1], 0.0, 0.0,
            g.atlas_uv[0], g.atlas_uv[1], g.atlas_uv[2], g.atlas_uv[3],
            g.bearing[0], g.bearing[1], 0.0, 0.0,
        ] {
            glyph_data.extend_from_slice(&f.to_le_bytes());
        }
    }
    let glyph_sb = ctx.alloc_buf(glyph_scene.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&glyph_scene));
    let glyph_gb = ctx.alloc_buf(glyph_data.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER, Some(&glyph_data));
    let glyph_ib = ctx.alloc_buf(2 * 48, vk::BufferUsageFlags::STORAGE_BUFFER, None);
    let glyph_cb = ctx.alloc_buf(16, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, None);

    let pool = ctx.alloc_descriptor_pool(
        &[
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 24 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 8 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 4 },
        ],
        8,
    );
    let rect_cs = ctx.alloc_descriptor_set(pool, ssbo_c3_dsl);
    let path_cs = ctx.alloc_descriptor_set(pool, ssbo_c3_dsl);
    let tex_cs = ctx.alloc_descriptor_set(pool, ssbo_c3_dsl);
    let glyph_cs = ctx.alloc_descriptor_set(pool, ssbo_c4_dsl);
    let rect_rs = ctx.alloc_descriptor_set(pool, rp_ssbo_ubo_dsl);
    let path_rs = ctx.alloc_descriptor_set(pool, rp_ssbo_ubo_dsl);
    let tex_rs = ctx.alloc_descriptor_set(pool, rp_tex_dsl);
    let glyph_rs = ctx.alloc_descriptor_set(pool, rp_tex_dsl);

    let write_ssbos = |set: u64, bufs: &[u64]| {
        let infos: Vec<_> = bufs
            .iter()
            .map(|&b| vk::DescriptorBufferInfo {
                buffer: vk::Buffer::from_raw(b),
                offset: 0,
                range: vk::WHOLE_SIZE,
            })
            .collect();
        let ws: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(i, bi)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(vk::DescriptorSet::from_raw(set))
                    .dst_binding(i as u32)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(std::slice::from_ref(bi))
            })
            .collect();
        // SAFETY: descriptor set and buffers are valid.
        unsafe {
            vkUpdateDescriptorSets(ctx.device, ws.len() as u32, ws.as_ptr().cast(), 0, std::ptr::null());
        }
    };
    write_ssbos(rect_cs, &[rect_sb.buf, rect_ib.buf, rect_cb.buf]);
    write_ssbos(path_cs, &[path_sb.buf, path_ib.buf, path_cb.buf]);
    write_ssbos(tex_cs, &[tex_sb.buf, tex_ib.buf, tex_cb.buf]);
    write_ssbos(glyph_cs, &[glyph_sb.buf, glyph_gb.buf, glyph_ib.buf, glyph_cb.buf]);

    let write_render = |set: u64, inst_b: u64, tex_view: Option<u64>| {
        let bi_inst = [vk::DescriptorBufferInfo {
            buffer: vk::Buffer::from_raw(inst_b),
            offset: 0,
            range: vk::WHOLE_SIZE,
        }];
        let bi_ubo = [vk::DescriptorBufferInfo {
            buffer: vk::Buffer::from_raw(screen_ubo.buf),
            offset: 0,
            range: vk::WHOLE_SIZE,
        }];
        let mut ws = vec![
            vk::WriteDescriptorSet::default()
                .dst_set(vk::DescriptorSet::from_raw(set))
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&bi_inst),
            vk::WriteDescriptorSet::default()
                .dst_set(vk::DescriptorSet::from_raw(set))
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(&bi_ubo),
        ];
        let ii = tex_view.map(|view| {
            [vk::DescriptorImageInfo {
                sampler: vk::Sampler::from_raw(sampler),
                image_view: vk::ImageView::from_raw(view),
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }]
        });
        if let Some(ref ii) = ii {
            ws.push(
                vk::WriteDescriptorSet::default()
                    .dst_set(vk::DescriptorSet::from_raw(set))
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(ii),
            );
        }
        // SAFETY: descriptor set, buffers, and image infos are valid.
        unsafe {
            vkUpdateDescriptorSets(ctx.device, ws.len() as u32, ws.as_ptr().cast(), 0, std::ptr::null());
        }
    };
    write_render(rect_rs, rect_ib.buf, None);
    write_render(path_rs, path_ib.buf, None);
    write_render(tex_rs, tex_ib.buf, Some(tex_img.view));
    write_render(glyph_rs, glyph_ib.buf, Some(atlas_img.view));

    let cb = ctx.alloc_cmdbuf();
    let begin = vk::CommandBufferBeginInfo::default()
        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
    let clear = vk::ClearValue { color: vk::ClearColorValue { float32: CLEAR_COLOR } };
    let rpb = vk::RenderPassBeginInfo::default()
        .render_pass(vk::RenderPass::from_raw(rp))
        .framebuffer(vk::Framebuffer::from_raw(fb))
        .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: ext })
        .clear_values(std::slice::from_ref(&clear));
    let vp = vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: h as f32, min_depth: 0.0, max_depth: 1.0 };
    let sc = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: ext };
    let copy_region = vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
        image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
    };
    // SAFETY: all pipelines, descriptors, buffers, and render pass objects are valid.
    unsafe {
        assert_eq!(vkBeginCommandBuffer(cb, (&begin as *const vk::CommandBufferBeginInfo).cast()), 0);
        for (c_pipe, c_pl, c_set, counter_b) in [
            (rect_cp, c3_pl, rect_cs, rect_cb.buf),
            (path_cp, c3_pl, path_cs, path_cb.buf),
            (tex_cp, c3_pl, tex_cs, tex_cb.buf),
            (glyph_cp, c4_pl, glyph_cs, glyph_cb.buf),
        ] {
            vkCmdFillBuffer(cb, counter_b, 0, 16, 0);
            let pre = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(vk::Buffer::from_raw(counter_b))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            vkCmdPipelineBarrier(
                cb,
                vk::PipelineStageFlags::TRANSFER.as_raw(),
                vk::PipelineStageFlags::COMPUTE_SHADER.as_raw(),
                0,
                0, std::ptr::null(),
                1, (&pre as *const vk::BufferMemoryBarrier).cast(),
                0, std::ptr::null(),
            );
            vkCmdBindPipeline(cb, vk::PipelineBindPoint::COMPUTE.as_raw() as u32, c_pipe);
            vkCmdBindDescriptorSets(cb, vk::PipelineBindPoint::COMPUTE.as_raw() as u32, c_pl, 0, 1, &c_set, 0, std::ptr::null());
            vkCmdDispatch(cb, 1, 1, 1);
            let post = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(vk::Buffer::from_raw(counter_b))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            vkCmdPipelineBarrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER.as_raw(),
                vk::PipelineStageFlags::VERTEX_SHADER.as_raw(),
                0,
                0, std::ptr::null(),
                1, (&post as *const vk::BufferMemoryBarrier).cast(),
                0, std::ptr::null(),
            );
        }

        vkCmdBeginRenderPass(cb, (&rpb as *const vk::RenderPassBeginInfo).cast(), 0);
        vkCmdSetViewport(cb, 0, 1, &vp);
        vkCmdSetScissor(cb, 0, 1, &sc);
        for (g_pipe, g_pl, g_set, inst_count) in [
            (rect_gp, r2_pl, rect_rs, 2u32),
            (path_gp, r2_pl, path_rs, 1),
            (tex_gp, r3_pl, tex_rs, 1),
            (glyph_gp, r3_pl, glyph_rs, 2),
        ] {
            vkCmdBindPipeline(cb, vk::PipelineBindPoint::GRAPHICS.as_raw() as u32, g_pipe);
            vkCmdBindDescriptorSets(cb, vk::PipelineBindPoint::GRAPHICS.as_raw() as u32, g_pl, 0, 1, &g_set, 0, std::ptr::null());
            vkCmdDraw(cb, 4, inst_count, 0, 0);
        }
        vkCmdEndRenderPass(cb);
        vkCmdCopyImageToBuffer(
            cb,
            fb_img.img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL.as_raw() as u32,
            readback.buf,
            1,
            (&copy_region as *const vk::BufferImageCopy).cast(),
        );
        assert_eq!(vkEndCommandBuffer(cb), 0);
    }
    ctx.submit_and_wait(cb, fence);
    // SAFETY: cb is idle.
    unsafe {
        vkFreeCommandBuffers(ctx.device, ctx.cmd_pool, 1, &cb);
    }

    // Verify queue progress + compute compaction counters for all 4 ops.
    let c_rect = u32::from_le_bytes(ctx.read_buf(&rect_cb, 4).try_into().unwrap());
    let c_path = u32::from_le_bytes(ctx.read_buf(&path_cb, 4).try_into().unwrap());
    let c_tex = u32::from_le_bytes(ctx.read_buf(&tex_cb, 4).try_into().unwrap());
    let c_glyph = u32::from_le_bytes(ctx.read_buf(&glyph_cb, 4).try_into().unwrap());
    assert_eq!((c_rect, c_path, c_tex, c_glyph), (2, 1, 1, 2));
    assert_eq!(daemon.tier2_backend.cs_invocation_count(), 256);
    assert_eq!(daemon.tier2_backend.draw_count(), 8);
    assert_eq!(daemon.tier2_backend.submission_count(), 3);

    // Compare complete frame against fresco_compute reference under the published tolerance.
    let px = ctx.read_buf(&readback, (w * h * 4) as usize);
    let vulkan_words: Vec<u32> = px
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], 255]))
        .collect();
    let frame = fc::Frame::pack(&scene, w, h, w);
    let reference = fc::reference::render(&frame);

    let (mut differ, mut over2, mut over8, mut worst) = (0usize, 0usize, 0usize, 0u32);
    for (r, v) in reference.iter().zip(&vulkan_words) {
        let d = [0, 8, 16]
            .iter()
            .map(|sh| ((r >> sh) & 255).abs_diff((v >> sh) & 255))
            .max()
            .unwrap();
        if d > 0 { differ += 1; }
        if d > 2 { over2 += 1; }
        if d > 8 { over8 += 1; }
        if d > worst { worst = d; }
    }
    eprintln!(
        "phase3g_fresco4: {w}x{h}: submissions={}, cs_dispatches={}, draws={}, counters=({c_rect},{c_path},{c_tex},{c_glyph}), differ={differ}, over2={over2}, over8={over8}, worst={worst}",
        daemon.tier2_backend.submission_count(),
        daemon.tier2_backend.cs_invocation_count(),
        daemon.tier2_backend.draw_count(),
    );
    let total = (w * h) as usize;
    assert!(over2 * 100 <= total, "{over2} of {total} pixels off by > 2");
    assert!(over8 * 200 <= total, "{over8} of {total} pixels off by > 8");
    assert!(worst <= 12, "worst channel delta {worst} > 12");

    for b in [
        readback, tex_stage, atlas_stage, screen_ubo,
        rect_sb, rect_ib, rect_cb,
        path_sb, path_ib, path_cb,
        tex_sb, tex_ib, tex_cb,
        glyph_sb, glyph_gb, glyph_ib, glyph_cb,
    ] {
        ctx.destroy_buf(b);
    }
    ctx.destroy_img(tex_img);
    ctx.destroy_img(atlas_img);
    ctx.destroy_img(fb_img);
    // SAFETY: teardown of all Vulkan objects owned by this test.
    unsafe {
        vkDestroyFence(ctx.device, fence, std::ptr::null());
        vkDestroySampler(ctx.device, sampler, std::ptr::null());
        vkDestroyDescriptorPool(ctx.device, pool, std::ptr::null());
        for p in [rect_cp, path_cp, tex_cp, glyph_cp, rect_gp, path_gp, tex_gp, glyph_gp] {
            vkDestroyPipeline(ctx.device, p, std::ptr::null());
        }
        for pl in [c3_pl, c4_pl, r2_pl, r3_pl] {
            vkDestroyPipelineLayout(ctx.device, pl, std::ptr::null());
        }
        for d in [ssbo_c3_dsl, ssbo_c4_dsl, rp_ssbo_ubo_dsl, rp_tex_dsl] {
            vkDestroyDescriptorSetLayout(ctx.device, d, std::ptr::null());
        }
        vkDestroyFramebuffer(ctx.device, fb, std::ptr::null());
        vkDestroyRenderPass(ctx.device, rp, std::ptr::null());
    }
}
