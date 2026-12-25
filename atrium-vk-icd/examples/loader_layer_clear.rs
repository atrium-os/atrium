//! `examples/loader_layer_clear` — a load-op clear through a view of some
//! layers of a 4-layer image clears those layers and no others.
//!
//! Each layer starts with its own bytes (a buffer copy). Then a pass with a
//! load-op clear and no draws, through either:
//!   - a 2D view of layer 2 (framebuffer of 1 layer), or
//!   - a 2D-array view of layers 1 and 2 (framebuffer of 2 layers),
//! begun with a render pass object or with dynamic rendering, on an RGBA8
//! colour image and on a D32 depth image: eight cases. Every texel of every
//! layer is read back: the viewed layers must hold the clear value, the rest
//! their own bytes.
use ash::vk;

const W: u32 = 16;
const H: u32 = 16;
const LAYERS: u32 = 4;

#[derive(Clone, Copy)]
enum Start {
    RenderPass,
    Dynamic,
}

struct Case {
    depth: bool,
    start: Start,
    /// The view's first layer and layer count.
    base: u32,
    count: u32,
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

/// Layer `l`'s starting texel (RGBA8 bytes or a D32 float's bits).
fn initial(depth: bool, l: u32) -> u32 {
    if depth {
        (0.1f32 * (l + 1) as f32).to_bits()
    } else {
        0x0101_0101 * (0x10 * (l + 1))
    }
}

fn cleared(depth: bool) -> u32 {
    if depth {
        1.0f32.to_bits()
    } else {
        0xffff_ffff
    }
}

fn main() -> std::process::ExitCode {
    // SAFETY: one device, used from this thread; every object outlives the
    // command buffers that use it, and the queue is idle before a read.
    unsafe {
        let entry = ash::Entry::load().expect("entry");
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let exts = [vk::KHR_PORTABILITY_ENUMERATION_NAME.as_ptr()];
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app)
                    .flags(vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR)
                    .enabled_extension_names(&exts),
                None,
            )
            .expect("instance");
        let pd = instance.enumerate_physical_devices().expect("pds")[0];
        let props = instance.get_physical_device_memory_properties(pd);
        let qi = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&[1.0])];
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        let dev = instance
            .create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qi).push_next(&mut v13), None)
            .expect("device");
        let queue = dev.get_device_queue(0, 0);
        let pool = dev
            .create_command_pool(&vk::CommandPoolCreateInfo::default().flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .expect("pool");
        let cb = dev
            .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
            .expect("cb")[0];

        let bytes = u64::from(W * H * 4 * LAYERS);
        let buf = dev
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )
            .expect("buffer");
        let breq = dev.get_buffer_memory_requirements(buf);
        let bmem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(breq.size).memory_type_index(memory_type(
                    &props,
                    breq.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )),
                None,
            )
            .expect("buffer memory");
        dev.bind_buffer_memory(buf, bmem, 0).expect("bind buffer");
        let map = dev.map_memory(bmem, 0, bytes, vk::MemoryMapFlags::empty()).expect("map").cast::<u32>();

        let mut cases = Vec::new();
        for depth in [false, true] {
            for start in [Start::RenderPass, Start::Dynamic] {
                for (base, count) in [(2, 1), (1, 2)] {
                    cases.push(Case { depth, start, base, count });
                }
            }
        }
        let mut failed = 0;
        for c in &cases {
            let (format, aspect, usage) = if c.depth {
                (vk::Format::D32_SFLOAT, vk::ImageAspectFlags::DEPTH, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT)
            } else {
                (vk::Format::R8G8B8A8_UNORM, vk::ImageAspectFlags::COLOR, vk::ImageUsageFlags::COLOR_ATTACHMENT)
            };
            let img = dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                        .mip_levels(1)
                        .array_layers(LAYERS)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .expect("image");
            let ireq = dev.get_image_memory_requirements(img);
            let imem = dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(ireq.size).memory_type_index(memory_type(
                        &props,
                        ireq.memory_type_bits,
                        vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    )),
                    None,
                )
                .expect("image memory");
            dev.bind_image_memory(img, imem, 0).expect("bind image");
            let view = dev
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(if c.count == 1 { vk::ImageViewType::TYPE_2D } else { vk::ImageViewType::TYPE_2D_ARRAY })
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: aspect,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: c.base,
                            layer_count: c.count,
                        }),
                    None,
                )
                .expect("view");
            let (rp, fb) = if matches!(c.start, Start::RenderPass) {
                let att = [vk::AttachmentDescription::default()
                    .format(format)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                    .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                    .initial_layout(vk::ImageLayout::GENERAL)
                    .final_layout(vk::ImageLayout::GENERAL)];
                let aref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::GENERAL }];
                let sub = if c.depth {
                    [vk::SubpassDescription::default()
                        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                        .depth_stencil_attachment(&aref[0])]
                } else {
                    [vk::SubpassDescription::default()
                        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                        .color_attachments(&aref)]
                };
                let rp = dev
                    .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub), None)
                    .expect("render pass");
                let v = [view];
                let fb = dev
                    .create_framebuffer(
                        &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&v).width(W).height(H).layers(c.count),
                        None,
                    )
                    .expect("framebuffer");
                (rp, fb)
            } else {
                (vk::RenderPass::null(), vk::Framebuffer::null())
            };

            for l in 0..LAYERS {
                for t in 0..W * H {
                    map.add((l * W * H + t) as usize).write_unaligned(initial(c.depth, l));
                }
            }
            let all = vk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: LAYERS };
            let region = [vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: all,
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
            }];
            let range = vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: LAYERS,
            };
            let barrier = |src: vk::AccessFlags, dst: vk::AccessFlags, old: vk::ImageLayout| {
                [vk::ImageMemoryBarrier::default()
                    .src_access_mask(src)
                    .dst_access_mask(dst)
                    .old_layout(old)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(img)
                    .subresource_range(range)]
            };
            let att_access = if c.depth {
                vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
            } else {
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE
            };
            let att_stage = if c.depth {
                vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS
            } else {
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
            };
            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } };
            let clear = if c.depth {
                vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }
            } else {
                vk::ClearValue { color: vk::ClearColorValue { float32: [1.0; 4] } }
            };

            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier(vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE, vk::ImageLayout::UNDEFINED),
            );
            dev.cmd_copy_buffer_to_image(cb, buf, img, vk::ImageLayout::GENERAL, &region);
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                att_stage,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier(vk::AccessFlags::TRANSFER_WRITE, att_access, vk::ImageLayout::GENERAL),
            );
            match c.start {
                Start::RenderPass => {
                    let cv = [clear];
                    dev.cmd_begin_render_pass(
                        cb,
                        &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(area).clear_values(&cv),
                        vk::SubpassContents::INLINE,
                    );
                    dev.cmd_end_render_pass(cb);
                }
                Start::Dynamic => {
                    let a = vk::RenderingAttachmentInfo::default()
                        .image_view(view)
                        .image_layout(vk::ImageLayout::GENERAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(clear);
                    let colours = [a];
                    let mut ri = vk::RenderingInfo::default().render_area(area).layer_count(c.count);
                    ri = if c.depth { ri.depth_attachment(&colours[0]) } else { ri.color_attachments(&colours) };
                    dev.cmd_begin_rendering(cb, &ri);
                    dev.cmd_end_rendering(cb);
                }
            }
            dev.cmd_pipeline_barrier(
                cb,
                att_stage,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier(att_access, vk::AccessFlags::TRANSFER_READ, vk::ImageLayout::GENERAL),
            );
            dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::GENERAL, buf, &region);
            let host = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            dev.end_command_buffer(cb).expect("end");
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
            dev.queue_wait_idle(queue).expect("wait");

            let name = format!(
                "{} {}, view of layers {}..{}",
                if c.depth { "D32" } else { "RGBA8" },
                if matches!(c.start, Start::RenderPass) { "render pass" } else { "dynamic rendering" },
                c.base,
                c.base + c.count - 1
            );
            let mut wrong = Vec::new();
            for l in 0..LAYERS {
                let want = if (c.base..c.base + c.count).contains(&l) { cleared(c.depth) } else { initial(c.depth, l) };
                let bad = (0..W * H).filter(|&t| map.add((l * W * H + t) as usize).read_unaligned() != want).count();
                if bad != 0 {
                    let got = map.add((l * W * H) as usize).read_unaligned();
                    wrong.push(format!("layer {l}: {bad} texels wrong, e.g. {got:#010x} want {want:#010x}"));
                }
            }
            if wrong.is_empty() {
                println!("{name}: ok");
            } else {
                println!("{name}: {}  WRONG", wrong.join("; "));
                failed += 1;
            }
            dev.device_wait_idle().ok();
            if fb != vk::Framebuffer::null() {
                dev.destroy_framebuffer(fb, None);
                dev.destroy_render_pass(rp, None);
            }
            dev.destroy_image_view(view, None);
            dev.destroy_image(img, None);
            dev.free_memory(imem, None);
        }
        dev.unmap_memory(bmem);
        dev.destroy_buffer(buf, None);
        dev.free_memory(bmem, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_device(None);
        instance.destroy_instance(None);
        if failed == 0 {
            println!("PASS: {} load-op clears through views of some layers clear those layers only", cases.len());
            0.into()
        } else {
            println!("FAIL: {failed} of {} cases wrong", cases.len());
            1.into()
        }
    }
}
