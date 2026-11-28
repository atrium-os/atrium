//! Offscreen Vulkan 8×8 triangle and tightly packed RGBA8 readback.
use ash::vk;
use std::fmt::Write as _;
use std::time::Instant;
#[path = "../../tests/common/triangle_shaders.rs"]
mod triangle_shaders;
use triangle_shaders::{build_constant_color_fs, build_passthrough_vs, build_vertex_color_fs, build_vertex_color_vs};

/// Pick a memory type that satisfies `type_filter` and carries
/// every flag in `want`.  Panics if none match.
unsafe fn find_memory_type(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    type_filter: u32,
    want: vk::MemoryPropertyFlags,
) -> u32 {
    let mp = instance.get_physical_device_memory_properties(physical);
    for i in 0..mp.memory_type_count {
        let suitable = (type_filter & (1u32 << i)) != 0;
        let has = mp.memory_types[i as usize].property_flags.contains(want);
        if suitable && has { return i; }
    }
    panic!("no compatible memory type for filter={type_filter:#b} props={want:?}");
}

const W: u32 = 8;
const H: u32 = 8;

pub enum Shading {
    Solid,
    VertexColor,
    VertexColorBenchmark { samples: usize, trace_calls: bool },
}

pub fn draw(shading: Shading) -> std::process::ExitCode {
    let benchmark = matches!(shading, Shading::VertexColorBenchmark { .. });
    let vertex_color = !matches!(shading, Shading::Solid);
    let entry = unsafe {
        match ash::Entry::load() {
            Ok(e)  => { println!("ash::Entry::load                  -> OK"); e }
            Err(e) => { eprintln!("ash::Entry::load                  -> ERROR: {e}"); return 1.into(); }
        }
    };

    let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let flags = vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR;
    let exts  = [vk::KHR_PORTABILITY_ENUMERATION_NAME.as_ptr()];
    let ic_info = vk::InstanceCreateInfo::default()
        .application_info(&app_info)
        .flags(flags)
        .enabled_extension_names(&exts);
    let instance = unsafe { entry.create_instance(&ic_info, None).expect("instance") };
    println!("vkCreateInstance                  -> OK");

    let pds = unsafe { instance.enumerate_physical_devices().expect("pds") };
    assert!(!pds.is_empty(), "no physical devices");
    let pd = pds[0];
    println!("vkEnumeratePhysicalDevices        -> OK, picked device[0]");

    // SAFETY: pd was enumerated from this live instance and is used with that instance.
    let (props, extensions) = unsafe {
        (instance.get_physical_device_properties(pd),
         instance.enumerate_device_extension_properties(pd).expect("device extensions"))
    };
    let name = props.device_name_as_c_str().expect("terminated device name");
    println!("Vulkan device {:?}, API {}.{}.{}", name,
        vk::api_version_major(props.api_version), vk::api_version_minor(props.api_version),
        vk::api_version_patch(props.api_version));
    println!("Vulkan limits maxImageDimension2D={} maxComputeWorkGroupCount={:?} maxComputeWorkGroupSize={:?}",
        props.limits.max_image_dimension2_d, props.limits.max_compute_work_group_count,
        props.limits.max_compute_work_group_size);
    for ext in &extensions {
        let name = ext.extension_name_as_c_str().expect("terminated extension name");
        println!("Vulkan device extension {:?} revision={}", name, ext.spec_version);
    }

    let qp = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(0)
        .queue_priorities(&[1.0]);
    let queue_infos = [qp];
    let dc_info = vk::DeviceCreateInfo::default().queue_create_infos(&queue_infos);
    let device = unsafe { instance.create_device(pd, &dc_info, None).expect("device") };
    let queue  = unsafe { device.get_device_queue(0, 0) };
    println!("vkCreateDevice / GetDeviceQueue   -> OK");

    // ── Shader modules. ─────────────────────────────────────────
    let (vs_spv, fs_spv) = if vertex_color {
        (build_vertex_color_vs(), build_vertex_color_fs())
    } else {
        (build_passthrough_vs(), build_constant_color_fs([1.0, 0.2, 0.2, 1.0]))
    };
    let vs_words: Vec<u32> = vs_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let fs_words: Vec<u32> = fs_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let vs = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&vs_words), None).expect("vs") };
    let fs = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&fs_words), None).expect("fs") };
    println!("vkCreateShaderModule x2           -> OK");

    // ── Vertex buffer (HOST_VISIBLE | HOST_COHERENT, VERTEX usage). ──
    let positions = [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]];
    let colors = [[224_u8, 32, 64, 48], [32, 208, 96, 176], [96, 64, 224, 240]];
    let mut vertices = Vec::new();
    for (pos, rgba) in positions.into_iter().zip(colors) {
        vertices.extend(pos);
        if vertex_color {
            vertices.extend(rgba.map(|c| f32::from(c) / 255.0));
        }
    }
    let vbuf_info = vk::BufferCreateInfo::default()
        .size(std::mem::size_of_val(vertices.as_slice()) as u64)
        .usage(vk::BufferUsageFlags::VERTEX_BUFFER)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let vbuf = unsafe { device.create_buffer(&vbuf_info, None).expect("vbuf") };
    let vreq = unsafe { device.get_buffer_memory_requirements(vbuf) };
    let vmt  = unsafe { find_memory_type(&instance, pd, vreq.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT) };
    let vmem = unsafe { device.allocate_memory(
        &vk::MemoryAllocateInfo::default().allocation_size(vreq.size).memory_type_index(vmt),
        None).expect("vmem") };
    unsafe { device.bind_buffer_memory(vbuf, vmem, 0).expect("bind vbuf"); }
    let vp_map = unsafe { device.map_memory(vmem, 0, vreq.size, vk::MemoryMapFlags::empty()).expect("map vbuf") };
    unsafe {
        // SAFETY: vmem maps the complete buffer, sized for these initialized f32 values.
        std::ptr::copy_nonoverlapping(vertices.as_ptr(), vp_map.cast::<f32>(), vertices.len());
    }
    unsafe { device.unmap_memory(vmem); }
    println!("vbuf write 3 NDC verts            -> OK");

    // ── Render target image (8x8 RGBA8, COLOR_ATTACHMENT + TRANSFER_SRC). ──
    let img_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .extent(vk::Extent3D { width: W, height: H, depth: 1 })
        .mip_levels(1).array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let color_img = unsafe { device.create_image(&img_info, None).expect("color_img") };
    let ireq = unsafe { device.get_image_memory_requirements(color_img) };
    let imt  = unsafe { find_memory_type(&instance, pd, ireq.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL) };
    let imem = unsafe { device.allocate_memory(
        &vk::MemoryAllocateInfo::default().allocation_size(ireq.size).memory_type_index(imt),
        None).expect("imem") };
    unsafe { device.bind_image_memory(color_img, imem, 0).expect("bind img"); }
    let color_view = unsafe { device.create_image_view(
        &vk::ImageViewCreateInfo::default()
            .image(color_img)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0, level_count: 1,
                base_array_layer: 0, layer_count: 1,
            }),
        None).expect("view") };
    println!("color_img + view (8x8 R8G8B8A8)   -> OK");

    // ── Render pass + framebuffer. ──────────────────────────────
    let color_att = vk::AttachmentDescription::default()
        .format(vk::Format::R8G8B8A8_UNORM)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
    let atts = [color_att];
    let color_ref = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_refs = [color_ref];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs);
    let subpasses = [subpass];
    // Make the completed attachment writes visible to the following image copy.
    let dependencies = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
    let render_pass = unsafe { device.create_render_pass(
        &vk::RenderPassCreateInfo::default()
            .attachments(&atts)
            .subpasses(&subpasses)
            .dependencies(&dependencies),
        None).expect("render_pass") };
    let fb_atts = [color_view];
    let framebuffer = unsafe { device.create_framebuffer(
        &vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&fb_atts)
            .width(W).height(H).layers(1),
        None).expect("fb") };
    println!("vkCreateRenderPass + Framebuffer  -> OK");

    // ── Graphics pipeline. ──────────────────────────────────────
    let stage_vs = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main");
    let stage_fs = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main");
    let stages = [stage_vs, stage_fs];
    let bindings = [vk::VertexInputBindingDescription {
        binding: 0, stride: if vertex_color { 28 } else { 12 }, input_rate: vk::VertexInputRate::VERTEX,
    }];
    let mut attrs = vec![vk::VertexInputAttributeDescription {
        location: 0, binding: 0,
        format: vk::Format::R32G32B32_SFLOAT, offset: 0,
    }];
    if vertex_color {
        attrs.push(vk::VertexInputAttributeDescription {
            location: 1, binding: 0, format: vk::Format::R32G32B32A32_SFLOAT, offset: 12,
        });
    }
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bindings)
        .vertex_attribute_descriptions(&attrs);
    let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1).scissor_count(1);
    let raster = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let multisample = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let attachments = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
    let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
    let pl_info = vk::PipelineLayoutCreateInfo::default();
    let pl = unsafe { device.create_pipeline_layout(&pl_info, None).expect("pl") };
    let cp_info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&raster)
        .multisample_state(&multisample)
        .color_blend_state(&blend)
        .dynamic_state(&dynamic)
        .layout(pl)
        .render_pass(render_pass)
        .subpass(0);
    let pipeline_start = Instant::now();
    // SAFETY: the pipeline references live shader modules, layout and render pass on this device.
    let pipelines = unsafe { device.create_graphics_pipelines(
        vk::PipelineCache::null(), &[cp_info], None).map_err(|(_, e)| e).expect("pipelines") };
    let pipeline_time = pipeline_start.elapsed();
    if benchmark {
        println!("BENCH pipeline_create_ns {}", pipeline_time.as_nanos());
    }
    let pipeline = pipelines[0];
    println!("vkCreateGraphicsPipelines         -> OK");

    // ── Readback buffer (HOST_VISIBLE, TRANSFER_DST). ───────────
    let rb_size: u64 = (W * H * 4) as u64;
    let rb_info = vk::BufferCreateInfo::default()
        .size(rb_size)
        .usage(vk::BufferUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let rb = unsafe { device.create_buffer(&rb_info, None).expect("rb") };
    let rbr = unsafe { device.get_buffer_memory_requirements(rb) };
    let rbmt = unsafe { find_memory_type(&instance, pd, rbr.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT) };
    let rbm = unsafe { device.allocate_memory(
        &vk::MemoryAllocateInfo::default().allocation_size(rbr.size).memory_type_index(rbmt),
        None).expect("rbm") };
    unsafe { device.bind_buffer_memory(rb, rbm, 0).expect("bind rb"); }
    // Seed the readback buffer with a sentinel so we can prove the
    // copy actually wrote it (vs the seed sticking through).
    let map = unsafe { device.map_memory(rbm, 0, rbr.size, vk::MemoryMapFlags::empty()).expect("map rb") };
    unsafe {
        std::ptr::write_bytes(map as *mut u8, 0xCD, rb_size as usize);
    }
    unsafe { device.unmap_memory(rbm); }
    println!("readback buffer (256B) + 0xCD seed -> OK");

    // ── Command buffer: render + copy. ──────────────────────────
    let cp = unsafe { device.create_command_pool(
        &vk::CommandPoolCreateInfo::default()
            .queue_family_index(0)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
        None).expect("cmd_pool") };
    let cbs = unsafe { device.allocate_command_buffers(
        &vk::CommandBufferAllocateInfo::default()
            .command_pool(cp).level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1)).expect("cbs") };
    let cb = cbs[0];

    unsafe { device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin"); }
    // Clear to opaque blue so a non-covered pixel proves the
    // clear actually ran (vs the image's zero-alloc).
    let clear = vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 1.0, 1.0] } };
    let clears = [clear];
    unsafe {
        device.cmd_begin_render_pass(cb,
            &vk::RenderPassBeginInfo::default()
                .render_pass(render_pass)
                .framebuffer(framebuffer)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: W, height: H },
                })
                .clear_values(&clears),
            vk::SubpassContents::INLINE);
        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipeline);
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32,
                                min_depth: 0.0, max_depth: 1.0 };
        device.cmd_set_viewport(cb, 0, &[vp]);
        let scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D { width: W, height: H },
        };
        device.cmd_set_scissor(cb, 0, &[scissor]);
        device.cmd_bind_vertex_buffers(cb, 0, &[vbuf], &[0]);
        device.cmd_draw(cb, 3, 1, 0, 0);
        device.cmd_end_render_pass(cb);
        // Copy color_img -> readback buffer (full image, tight pack).
        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(0)
            .buffer_image_height(0)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0, base_array_layer: 0, layer_count: 1,
            })
            .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
            .image_extent(vk::Extent3D { width: W, height: H, depth: 1 });
        device.cmd_copy_image_to_buffer(
            cb, color_img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, rb, &[region]);
        let publish = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ);
        device.cmd_pipeline_barrier(
            cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(), &[publish], &[], &[],
        );
        device.end_command_buffer(cb).expect("end");
    }
    let cbs_to_submit = [cb];
    let submits = [vk::SubmitInfo::default().command_buffers(&cbs_to_submit)];
    // SAFETY: cb is executable, recorded for queue family 0 and reused only after idle.
    let submit = || unsafe { device.queue_submit(queue, &submits, vk::Fence::null()).expect("submit") };
    // SAFETY: the device and submitted resources are live throughout the measurement.
    let wait = || unsafe { device.device_wait_idle().expect("wait_idle") };
    if let Shading::VertexColorBenchmark { samples, trace_calls } = shading {
        const WARMUP: usize = 10;
        let mut elapsed_ns = vec![0u128; WARMUP + samples];
        let mut submit_ns = if trace_calls { vec![0u128; elapsed_ns.len()] } else { Vec::new() };
        let loop_start = Instant::now();
        for (i, elapsed) in elapsed_ns.iter_mut().enumerate() {
            let start = Instant::now();
            submit();
            if trace_calls { submit_ns[i] = start.elapsed().as_nanos(); }
            wait();
            *elapsed = start.elapsed().as_nanos();
        }
        println!("BENCH submit_loop_ns {}", loop_start.elapsed().as_nanos());
        // Emit samples after the loop so output handling is outside the measured interval.
        for (i, elapsed) in elapsed_ns.iter().enumerate() {
            let phase = if i < WARMUP { "warmup" } else { "sample" };
            println!("BENCH submit_wait_ns {phase} {i} {elapsed}");
            if trace_calls {
                println!("TRACE submit_ns {} wait_idle_ns {} draw {}", submit_ns[i], elapsed - submit_ns[i], i);
            }
        }
    } else {
        submit();
        wait();
    }
    println!("render + copy + WaitIdle          -> OK");

    // ── Pull readback through OP_GPU_BUFFER_READ. ───────────────
    let map = unsafe { device.map_memory(rbm, 0, rbr.size, vk::MemoryMapFlags::empty()).expect("map rb 2") };
    let range = vk::MappedMemoryRange::default()
        .memory(rbm).offset(0).size(rbr.size);
    unsafe { device.invalidate_mapped_memory_ranges(&[range]).expect("invalidate"); }
    let mut pixels = vec![0u8; (W * H * 4) as usize];
    unsafe { std::ptr::copy_nonoverlapping(
        map as *const u8, pixels.as_mut_ptr(), pixels.len()); }
    unsafe { device.unmap_memory(rbm); }

    // Pixel centers in this triangle have barycentric weights in sixteenths.
    // All color deltas are multiples of 16, so UNORM rounding has no ties.
    let expected_center = if vertex_color { [140, 77, 130, 144] } else { [255, 51, 51, 255] };
    let blue = [0, 0, 255, 255];
    let center = &pixels[(3 * W as usize + 3) * 4..][..4];
    println!("pixel(3,3) inside  -> {center:?} (want {expected_center:?})");
    println!("pixel(0,0) cleared -> {:?} (want {blue:?})", &pixels[..4]);
    let mut raw = String::with_capacity(pixels.len() * 2);
    for byte in &pixels {
        write!(raw, "{byte:02x}").expect("format RGBA8 readback");
    }
    println!("RGBA8 {W}x{H} {raw}");
    let interior: Vec<_> = pixels.chunks_exact(4).filter(|p| *p != blue).collect();
    let cleared = pixels.len() / 4 - interior.len();
    let mut colors = interior.clone();
    colors.sort_unstable();
    colors.dedup();
    println!("coverage: {} interior, {cleared} blue, {} interior colors", interior.len(), colors.len());
    let ok = center == expected_center && pixels[..4] == blue && interior.len() == 8
        && colors.len() == if vertex_color { 8 } else { 1 };

    // ── Cleanup. ────────────────────────────────────────────────
    unsafe {
        device.free_command_buffers(cp, &[cb]);
        device.destroy_command_pool(cp, None);
        device.destroy_buffer(rb, None);
        device.free_memory(rbm, None);
        device.destroy_pipeline(pipeline, None);
        device.destroy_pipeline_layout(pl, None);
        device.destroy_framebuffer(framebuffer, None);
        device.destroy_render_pass(render_pass, None);
        device.destroy_image_view(color_view, None);
        device.destroy_image(color_img, None);
        device.free_memory(imem, None);
        device.destroy_buffer(vbuf, None);
        device.free_memory(vmem, None);
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }
    if ok {
        println!("PASS: clear colour and triangle readback");
        0.into()
    } else {
        eprintln!("FAIL: clear colour not applied or triangle missing");
        1.into()
    }
}
