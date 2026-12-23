//! The Vulkan backend of the device interface. Headless: it renders into its
//! own images and copies them out. Vulkan 1.0 core and no extensions, so it
//! runs on the Atrium ICD, a vendor driver or a software rasteriser alike.

use std::collections::HashMap;

use ash::vk;

use crate::device::{
    BufferId, BufferUse, Device, Draw, Error, Pass, PipelineDesc, PipelineId, Result,
    MAX_DRAW_CONSTANTS,
};

const COLOUR: vk::Format = vk::Format::R32G32B32A32_SFLOAT;
const VISIBILITY: vk::Format = vk::Format::R32G32_UINT;
const DEPTH: vk::Format = vk::Format::D32_SFLOAT;
/// The largest target side, matching the reference renderer.
const MAX_EXTENT: u32 = 4096;
/// How long one pass may take before the device is treated as hung.
const PASS_TIMEOUT_NS: u64 = 30_000_000_000;

fn failed(what: &'static str) -> impl Fn(vk::Result) -> Error {
    move |code| Error::Device(format!("{what}: {code}"))
}

#[derive(Clone, Copy, Default)]
struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
}

#[derive(Clone, Copy, Default)]
struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    bytes: u64,
}

struct Pipeline {
    pipeline: vk::Pipeline,
    layout: vk::PipelineLayout,
    constants: u32,
}

pub struct Vulkan {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    memory: vk::PhysicalDeviceMemoryProperties,
    name: String,
    extent: vk::Extent2D,
    colour: Image,
    visibility: Image,
    depth: Image,
    render_pass: vk::RenderPass,
    framebuffer: vk::Framebuffer,
    colour_out: Buffer,
    visibility_out: Buffer,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    fence: vk::Fence,
    buffers: HashMap<u32, (Buffer, BufferUse)>,
    pipelines: HashMap<u32, Pipeline>,
    next_id: u32,
    /// Whether a pass has completed, so that there is something to read.
    rendered: bool,
}

impl Vulkan {
    /// Open the first adapter with a graphics queue, or the first whose name
    /// contains `LUDUS_VK_DEVICE` if that is set, with a target of this size.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        if !(1..=MAX_EXTENT).contains(&width) || !(1..=MAX_EXTENT).contains(&height) {
            return Err(Error::Invalid("target extent"));
        }
        // SAFETY: loading the system Vulkan loader runs its initialisers and
        // nothing else; no Vulkan object exists yet.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| Error::Device(format!("Vulkan loader: {e}")))?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_0);
        let info = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: `info` and what it points to live across the call.
        let instance =
            unsafe { entry.create_instance(&info, None) }.map_err(failed("create instance"))?;

        let chosen = Self::choose(&instance);
        let (physical, family, name) = match chosen {
            Ok(found) => found,
            Err(e) => {
                // SAFETY: nothing was created from the instance.
                unsafe { instance.destroy_instance(None) };
                return Err(e);
            }
        };
        let priorities = [1.0];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
        // SAFETY: `physical` came from this instance and `family` is one of
        // its queue families with at least one queue.
        let device = match unsafe { instance.create_device(physical, &info, None) } {
            Ok(device) => device,
            Err(code) => {
                // SAFETY: nothing was created from the instance.
                unsafe { instance.destroy_instance(None) };
                return Err(failed("create device")(code));
            }
        };
        // SAFETY: the device was created with one queue in `family`.
        let queue = unsafe { device.get_device_queue(family, 0) };
        // SAFETY: `physical` belongs to `instance`.
        let memory = unsafe { instance.get_physical_device_memory_properties(physical) };

        // From here every handle lives in `this`, whose drop releases
        // whatever was created before a failure; null handles are skipped.
        let mut this = Self {
            _entry: entry,
            instance,
            device,
            queue,
            memory,
            name,
            extent: vk::Extent2D { width, height },
            colour: Image::default(),
            visibility: Image::default(),
            depth: Image::default(),
            render_pass: vk::RenderPass::null(),
            framebuffer: vk::Framebuffer::null(),
            colour_out: Buffer::default(),
            visibility_out: Buffer::default(),
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            fence: vk::Fence::null(),
            buffers: HashMap::new(),
            pipelines: HashMap::new(),
            next_id: 1,
            rendered: false,
        };
        this.build_target(family)?;
        Ok(this)
    }

    fn choose(instance: &ash::Instance) -> Result<(vk::PhysicalDevice, u32, String)> {
        let wanted = std::env::var("LUDUS_VK_DEVICE").ok();
        // SAFETY: the instance is live.
        let devices = unsafe { instance.enumerate_physical_devices() }
            .map_err(failed("enumerate adapters"))?;
        for physical in devices {
            // SAFETY: `physical` came from this instance.
            let properties = unsafe { instance.get_physical_device_properties(physical) };
            let name = properties
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if wanted.as_ref().is_some_and(|w| !name.contains(w.as_str())) {
                continue;
            }
            // SAFETY: as above.
            let families =
                unsafe { instance.get_physical_device_queue_family_properties(physical) };
            let family = (0u32..)
                .zip(&families)
                .find(|(_, f)| f.queue_count > 0 && f.queue_flags.contains(vk::QueueFlags::GRAPHICS));
            let Some((family, _)) = family else { continue };
            for (format, feature, what) in [
                (COLOUR, vk::FormatFeatureFlags::COLOR_ATTACHMENT, "32-bit float colour target"),
                (VISIBILITY, vk::FormatFeatureFlags::COLOR_ATTACHMENT, "32-bit integer target"),
                (DEPTH, vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT, "32-bit float depth"),
            ] {
                // SAFETY: as above.
                let props =
                    unsafe { instance.get_physical_device_format_properties(physical, format) };
                if !props.optimal_tiling_features.contains(feature) {
                    return Err(Error::Unsupported(what));
                }
            }
            return Ok((physical, family, name));
        }
        Err(Error::Unsupported("no Vulkan adapter with a graphics queue"))
    }

    fn memory_type(&self, allowed: u32, wanted: vk::MemoryPropertyFlags) -> Result<u32> {
        (0u32..)
            .zip(self.memory.memory_types.iter())
            .take(self.memory.memory_type_count as usize)
            .find(|(i, t)| allowed & (1 << i) != 0 && t.property_flags.contains(wanted))
            .map(|(i, _)| i)
            .ok_or(Error::Unsupported("memory type"))
    }

    fn image(
        &self,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
        out: &mut Image,
    ) -> Result<()> {
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: self.extent.width, height: self.extent.height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: the device is live and `info` is complete. Each handle is
        // stored in `out` as soon as it exists, so drop releases it.
        unsafe {
            out.image = self.device.create_image(&info, None).map_err(failed("create image"))?;
            let needs = self.device.get_image_memory_requirements(out.image);
            let kind =
                self.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            out.memory =
                self.device.allocate_memory(&info, None).map_err(failed("image memory"))?;
            self.device
                .bind_image_memory(out.image, out.memory, 0)
                .map_err(failed("bind image"))?;
            let info = vk::ImageViewCreateInfo::default()
                .image(out.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: aspect,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            out.view = self.device.create_image_view(&info, None).map_err(failed("image view"))?;
        }
        Ok(())
    }

    /// A buffer in memory the host can map.
    fn host_buffer(&self, bytes: u64, usage: vk::BufferUsageFlags, out: &mut Buffer) -> Result<()> {
        let info = vk::BufferCreateInfo::default()
            .size(bytes)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: the device is live and `info` is complete. Each handle is
        // stored in `out` as soon as it exists, so the caller can release it.
        unsafe {
            out.buffer = self.device.create_buffer(&info, None).map_err(failed("create buffer"))?;
            let needs = self.device.get_buffer_memory_requirements(out.buffer);
            let kind = self.memory_type(
                needs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            let info = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(kind);
            out.memory =
                self.device.allocate_memory(&info, None).map_err(failed("buffer memory"))?;
            self.device
                .bind_buffer_memory(out.buffer, out.memory, 0)
                .map_err(failed("bind buffer"))?;
        }
        out.bytes = bytes;
        Ok(())
    }

    fn release(&self, buffer: Buffer) {
        // SAFETY: the handles are null or were created from this device, and
        // nothing submitted still uses them: every pass is waited for.
        unsafe {
            self.device.destroy_buffer(buffer.buffer, None);
            self.device.free_memory(buffer.memory, None);
        }
    }

    fn build_target(&mut self, family: u32) -> Result<()> {
        let attachment = vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC;
        let mut image = Image::default();
        let made = self.image(COLOUR, attachment, vk::ImageAspectFlags::COLOR, &mut image);
        self.colour = image;
        made?;
        let mut image = Image::default();
        let made = self.image(VISIBILITY, attachment, vk::ImageAspectFlags::COLOR, &mut image);
        self.visibility = image;
        made?;
        let mut image = Image::default();
        let made = self.image(
            DEPTH,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
            vk::ImageAspectFlags::DEPTH,
            &mut image,
        );
        self.depth = image;
        made?;

        let colour = |format| {
            vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
        };
        let attachments = [
            colour(COLOUR),
            colour(VISIBILITY),
            vk::AttachmentDescription::default()
                .format(DEPTH)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
        ];
        let colours = [
            vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            },
            vk::AttachmentReference {
                attachment: 1,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            },
        ];
        let depth = vk::AttachmentReference {
            attachment: 2,
            layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        };
        let subpasses = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&colours)
            .depth_stencil_attachment(&depth)];
        let info =
            vk::RenderPassCreateInfo::default().attachments(&attachments).subpasses(&subpasses);
        // SAFETY: the device is live; `info` and its arrays outlive the call.
        self.render_pass = unsafe { self.device.create_render_pass(&info, None) }
            .map_err(failed("create render pass"))?;

        let views = [self.colour.view, self.visibility.view, self.depth.view];
        let info = vk::FramebufferCreateInfo::default()
            .render_pass(self.render_pass)
            .attachments(&views)
            .width(self.extent.width)
            .height(self.extent.height)
            .layers(1);
        // SAFETY: the views match the render pass's attachments and extent.
        self.framebuffer = unsafe { self.device.create_framebuffer(&info, None) }
            .map_err(failed("create framebuffer"))?;

        let pixels = u64::from(self.extent.width) * u64::from(self.extent.height);
        let mut buffer = Buffer::default();
        let made = self.host_buffer(pixels * 16, vk::BufferUsageFlags::TRANSFER_DST, &mut buffer);
        self.colour_out = buffer;
        made?;
        let mut buffer = Buffer::default();
        let made = self.host_buffer(pixels * 8, vk::BufferUsageFlags::TRANSFER_DST, &mut buffer);
        self.visibility_out = buffer;
        made?;

        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(family);
        // SAFETY: the device is live and `family` is the queue's family.
        self.pool = unsafe { self.device.create_command_pool(&info, None) }
            .map_err(failed("create command pool"))?;
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: the pool is live; one buffer is asked for.
        let commands = unsafe { self.device.allocate_command_buffers(&info) }
            .map_err(failed("allocate commands"))?;
        self.commands = commands.first().copied().ok_or(Error::Device("no command buffer".into()))?;
        // SAFETY: the device is live.
        self.fence = unsafe { self.device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(failed("create fence"))?;
        Ok(())
    }

    fn id(&mut self) -> Result<u32> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or(Error::Invalid("ids exhausted"))?;
        Ok(id)
    }

    /// Record and submit the pass, and wait for it.
    fn submit(&mut self, pass: &Pass<'_>, pipeline: &Pipeline) -> Result<()> {
        let area = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: self.extent };
        let clears = [
            vk::ClearValue { color: vk::ClearColorValue { float32: pass.clear } },
            vk::ClearValue { color: vk::ClearColorValue { uint32: [0; 4] } },
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
        ];
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.framebuffer)
            .render_area(area)
            .clear_values(&clears);
        let whole = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: self.extent.width,
                height: self.extent.height,
                depth: 1,
            });
        let (device, commands) = (&self.device, self.commands);
        // SAFETY: every handle recorded belongs to this device and stays
        // alive until the fence below signals: the caller checked each draw's
        // buffers, index count and constants against what was created, and
        // nothing is destroyed while a pass is outstanding. The command
        // buffer is idle because the previous pass was waited for.
        unsafe {
            device
                .reset_command_buffer(commands, vk::CommandBufferResetFlags::empty())
                .map_err(failed("reset commands"))?;
            device
                .begin_command_buffer(commands, &vk::CommandBufferBeginInfo::default())
                .map_err(failed("begin commands"))?;
            device.cmd_begin_render_pass(commands, &begin, vk::SubpassContents::INLINE);
            device.cmd_bind_pipeline(commands, vk::PipelineBindPoint::GRAPHICS, pipeline.pipeline);
            for draw in pass.draws {
                let (Some((vertices, _)), Some((indices, _))) =
                    (self.buffers.get(&draw.vertices.0), self.buffers.get(&draw.indices.0))
                else {
                    continue;
                };
                device.cmd_bind_vertex_buffers(commands, 0, &[vertices.buffer], &[0]);
                device.cmd_bind_index_buffer(commands, indices.buffer, 0, vk::IndexType::UINT32);
                device.cmd_push_constants(
                    commands,
                    pipeline.layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    &draw.constants,
                );
                device.cmd_draw_indexed(commands, draw.index_count, 1, 0, 0, 0);
            }
            device.cmd_end_render_pass(commands);
            for (image, out) in [
                (self.colour.image, self.colour_out.buffer),
                (self.visibility.image, self.visibility_out.buffer),
            ] {
                device.cmd_copy_image_to_buffer(
                    commands,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    out,
                    &[whole],
                );
            }
            device.end_command_buffer(commands).map_err(failed("end commands"))?;
            let buffers = [commands];
            let submit = [vk::SubmitInfo::default().command_buffers(&buffers)];
            device.reset_fences(&[self.fence]).map_err(failed("reset fence"))?;
            device.queue_submit(self.queue, &submit, self.fence).map_err(failed("submit"))?;
            device
                .wait_for_fences(&[self.fence], true, PASS_TIMEOUT_NS)
                .map_err(failed("wait for the pass"))?;
        }
        Ok(())
    }

    /// Copy a readback buffer out as little-endian 32-bit words.
    fn read(&self, from: Buffer) -> Result<Vec<u32>> {
        if !self.rendered {
            return Err(Error::Invalid("nothing rendered"));
        }
        let bytes = usize::try_from(from.bytes).map_err(|_| Error::Invalid("readback size"))?;
        let mut words = vec![0u32; bytes / 4];
        // SAFETY: the memory is host-visible, `from.bytes` long and not
        // mapped elsewhere; the pass that wrote it has completed. The copy
        // stays inside both the mapping and `words`.
        unsafe {
            let mapped = self
                .device
                .map_memory(from.memory, 0, from.bytes, vk::MemoryMapFlags::empty())
                .map_err(failed("map readback"))?;
            std::ptr::copy_nonoverlapping(
                mapped.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                words.len() * 4,
            );
            self.device.unmap_memory(from.memory);
        }
        Ok(words.into_iter().map(u32::from_le).collect())
    }
}

impl Device for Vulkan {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn extent(&self) -> (u32, u32) {
        (self.extent.width, self.extent.height)
    }

    fn create_buffer(&mut self, usage: BufferUse, bytes: &[u8]) -> Result<BufferId> {
        if bytes.is_empty() {
            return Err(Error::Invalid("empty buffer"));
        }
        let size = u64::try_from(bytes.len()).map_err(|_| Error::Invalid("buffer size"))?;
        let flags = match usage {
            BufferUse::Vertex => vk::BufferUsageFlags::VERTEX_BUFFER,
            BufferUse::Index => vk::BufferUsageFlags::INDEX_BUFFER,
        };
        let id = self.id()?;
        let mut buffer = Buffer::default();
        let filled = self.host_buffer(size, flags, &mut buffer).and_then(|()| {
            // SAFETY: the memory was just allocated host-visible with at
            // least `size` bytes and is mapped nowhere else; the copy is
            // `bytes.len()` long on both sides.
            unsafe {
                let mapped = self
                    .device
                    .map_memory(buffer.memory, 0, size, vk::MemoryMapFlags::empty())
                    .map_err(failed("map buffer"))?;
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast::<u8>(), bytes.len());
                self.device.unmap_memory(buffer.memory);
            }
            Ok(())
        });
        if let Err(e) = filled {
            self.release(buffer);
            return Err(e);
        }
        self.buffers.insert(id, (buffer, usage));
        Ok(BufferId(id))
    }

    fn destroy_buffer(&mut self, buffer: BufferId) {
        if let Some((buffer, _)) = self.buffers.remove(&buffer.0) {
            self.release(buffer);
        }
    }

    fn create_pipeline(&mut self, desc: &PipelineDesc<'_>) -> Result<PipelineId> {
        let constants = usize::try_from(desc.draw_constants).unwrap_or(usize::MAX);
        if constants == 0 || constants > MAX_DRAW_CONSTANTS || constants % 4 != 0 {
            return Err(Error::Invalid("draw constants size"));
        }
        if desc.vertex_stride < 12 || desc.vertex_stride > 2048 {
            return Err(Error::Invalid("vertex stride"));
        }
        let id = self.id()?;
        let stages_used = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        let ranges = [vk::PushConstantRange::default()
            .stage_flags(stages_used)
            .offset(0)
            .size(desc.draw_constants)];
        let device = &self.device;
        // SAFETY: the device is live, each create-info and the arrays it
        // borrows outlive its call, and the shader modules are destroyed
        // only after the pipeline that was built from them exists or failed.
        let (layout, built) = unsafe {
            let layout = device
                .create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&ranges),
                    None,
                )
                .map_err(failed("create pipeline layout"))?;
            let vertex = device
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(desc.vertex), None);
            let fragment = device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(desc.fragment),
                None,
            );
            let built = match (&vertex, &fragment) {
                (Ok(vertex), Ok(fragment)) => {
                    let stages = [
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::VERTEX)
                            .module(*vertex)
                            .name(c"main"),
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::FRAGMENT)
                            .module(*fragment)
                            .name(c"main"),
                    ];
                    let bindings = [vk::VertexInputBindingDescription::default()
                        .binding(0)
                        .stride(desc.vertex_stride)
                        .input_rate(vk::VertexInputRate::VERTEX)];
                    let attributes = [vk::VertexInputAttributeDescription::default()
                        .location(0)
                        .binding(0)
                        .format(vk::Format::R32G32B32_SFLOAT)
                        .offset(0)];
                    let input = vk::PipelineVertexInputStateCreateInfo::default()
                        .vertex_binding_descriptions(&bindings)
                        .vertex_attribute_descriptions(&attributes);
                    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
                    let viewports = [vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: self.extent.width as f32,
                        height: self.extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }];
                    let scissors = [vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: self.extent,
                    }];
                    let viewport = vk::PipelineViewportStateCreateInfo::default()
                        .viewports(&viewports)
                        .scissors(&scissors);
                    let raster = vk::PipelineRasterizationStateCreateInfo::default()
                        .polygon_mode(vk::PolygonMode::FILL)
                        .cull_mode(vk::CullModeFlags::NONE)
                        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                        .line_width(1.0);
                    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
                    let depth = vk::PipelineDepthStencilStateCreateInfo::default()
                        .depth_test_enable(true)
                        .depth_write_enable(true)
                        .depth_compare_op(vk::CompareOp::GREATER);
                    let written = vk::PipelineColorBlendAttachmentState::default()
                        .color_write_mask(vk::ColorComponentFlags::RGBA);
                    let targets = [written, written];
                    let blend =
                        vk::PipelineColorBlendStateCreateInfo::default().attachments(&targets);
                    let info = vk::GraphicsPipelineCreateInfo::default()
                        .stages(&stages)
                        .vertex_input_state(&input)
                        .input_assembly_state(&assembly)
                        .viewport_state(&viewport)
                        .rasterization_state(&raster)
                        .multisample_state(&multisample)
                        .depth_stencil_state(&depth)
                        .color_blend_state(&blend)
                        .layout(layout)
                        .render_pass(self.render_pass)
                        .subpass(0);
                    device
                        .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                        .map_err(|(_, code)| failed("create pipeline")(code))
                        .and_then(|made| {
                            made.first().copied().ok_or(Error::Device("no pipeline".into()))
                        })
                }
                _ => Err(Error::Invalid("shader module")),
            };
            for module in [vertex, fragment].into_iter().flatten() {
                device.destroy_shader_module(module, None);
            }
            (layout, built)
        };
        match built {
            Ok(pipeline) => {
                self.pipelines.insert(
                    id,
                    Pipeline { pipeline, layout, constants: desc.draw_constants },
                );
                Ok(PipelineId(id))
            }
            Err(e) => {
                // SAFETY: the layout was created above and nothing uses it.
                unsafe { self.device.destroy_pipeline_layout(layout, None) };
                Err(e)
            }
        }
    }

    fn render(&mut self, pass: &Pass<'_>) -> Result<()> {
        let pipeline =
            self.pipelines.remove(&pass.pipeline.0).ok_or(Error::Invalid("unknown pipeline"))?;
        let checked = pass.draws.iter().try_for_each(|draw| self.check(draw, &pipeline));
        let result = checked.and_then(|()| self.submit(pass, &pipeline));
        self.pipelines.insert(pass.pipeline.0, pipeline);
        self.rendered = result.is_ok();
        result
    }

    fn read_colour(&mut self) -> Result<Vec<[f32; 4]>> {
        let words = self.read(self.colour_out)?;
        Ok(words
            .chunks_exact(4)
            .map(|px| [px[0], px[1], px[2], px[3]].map(f32::from_bits))
            .collect())
    }

    fn read_visibility(&mut self) -> Result<Vec<[u32; 2]>> {
        let words = self.read(self.visibility_out)?;
        Ok(words.chunks_exact(2).map(|px| [px[0], px[1]]).collect())
    }
}

impl Vulkan {
    /// A draw may name only live buffers of the right kind, an index count
    /// its index buffer holds, and constants of the pipeline's size.
    fn check(&self, draw: &Draw, pipeline: &Pipeline) -> Result<()> {
        let Some((_, BufferUse::Vertex)) = self.buffers.get(&draw.vertices.0) else {
            return Err(Error::Invalid("vertex buffer"));
        };
        let Some((indices, BufferUse::Index)) = self.buffers.get(&draw.indices.0) else {
            return Err(Error::Invalid("index buffer"));
        };
        if u64::from(draw.index_count) > indices.bytes / 4 {
            return Err(Error::Invalid("index count"));
        }
        if u32::try_from(draw.constants.len()) != Ok(pipeline.constants) {
            return Err(Error::Invalid("draw constants"));
        }
        Ok(())
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        // SAFETY: every handle is null or was created from this device, the
        // device is idle after the wait, and each is destroyed once, children
        // before the device and the device before the instance.
        unsafe {
            let _ = self.device.device_wait_idle();
            for (_, pipeline) in self.pipelines.drain() {
                self.device.destroy_pipeline(pipeline.pipeline, None);
                self.device.destroy_pipeline_layout(pipeline.layout, None);
            }
            for (_, (buffer, _)) in self.buffers.drain() {
                self.device.destroy_buffer(buffer.buffer, None);
                self.device.free_memory(buffer.memory, None);
            }
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            for buffer in [self.colour_out, self.visibility_out] {
                self.device.destroy_buffer(buffer.buffer, None);
                self.device.free_memory(buffer.memory, None);
            }
            self.device.destroy_framebuffer(self.framebuffer, None);
            self.device.destroy_render_pass(self.render_pass, None);
            for image in [self.colour, self.visibility, self.depth] {
                self.device.destroy_image_view(image.view, None);
                self.device.destroy_image(image.image, None);
                self.device.free_memory(image.memory, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
