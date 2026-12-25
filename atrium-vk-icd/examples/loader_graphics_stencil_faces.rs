//! `examples/loader_graphics_stencil_faces`: the stencil cases a single
//! op per pass cannot show, on a D32_SFLOAT_S8_UINT target cleared to
//! depth 1.0, stencil 0xff.
//!
//! 1. Separate faces: the left half is drawn with a front-facing
//!    triangle, the right half with a back-facing one (scissored), in one
//!    pipeline whose front face REPLACEs with reference 0x35 through write
//!    mask 0x0f, and whose back face INVERTs through 0xff. Left becomes
//!    (0xff & 0xf0) | (0x35 & 0x0f) = 0xf5, right 0x00.
//! 2. depth_fail ZERO: an occluder writes depth 0.2 over rows 4..8 (no
//!    stencil), then a full-screen triangle at depth 0.5 tests LESS with
//!    depth_fail ZERO and pass KEEP: behind the occluder stencil becomes 0.
//! 3. Read-back: full-screen EQUAL 0xf5 paints green, EQUAL 0x00 blue.
//!
//! Expected: left outside the band green, everything else blue. A write
//! mask ignored leaves the left 0x35 (black); one face's ops used for both
//! makes both halves the same colour; depth_fail ignored leaves the left
//! band green.

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
    ExecutionModel, FunctionControl, MemoryModel, StorageClass,
};

/// Vertex shader: reads `vec3` Location=0, writes `vec4(pos, 1.0)`
/// as `gl_Position`.  Same shape as the test-suite passthrough VS
/// but built inline so the example has no internal-test
/// dependencies.
fn build_passthrough_vs() -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3  = b.type_pointer(None, StorageClass::Input, vec3);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let c_zero  = b.constant_bit32(i32_ty, 0u32);
    let c_one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let pos = b.load(vec3, None, in_pos, None, vec![]).unwrap();
    let x = b.composite_extract(f32_ty, None, pos, vec![0]).unwrap();
    let y = b.composite_extract(f32_ty, None, pos, vec![1]).unwrap();
    let z = b.composite_extract(f32_ty, None, pos, vec![2]).unwrap();
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, c_one_f]).unwrap();
    let dst = b.access_chain(ptr_out_vec4, None, pv_var, vec![c_zero]).unwrap();
    b.store(dst, pos4, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv_var]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

/// Fragment shader: writes a constant RGBA colour to Location=0.
fn build_constant_color_fs(rgba: [f32; 4]) -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4_f32);
    let cs: Vec<_> = rgba.iter()
        .map(|x| b.constant_bit32(f32_ty, x.to_bits())).collect();
    let color = b.constant_composite(vec4_f32, cs);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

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

const W: u32 = 16;
const H: u32 = 16;

fn main() -> std::process::ExitCode {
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

    let qp = vk::DeviceQueueCreateInfo::default()
        .queue_family_index(0)
        .queue_priorities(&[1.0]);
    let queue_infos = [qp];
    let dc_info = vk::DeviceCreateInfo::default().queue_create_infos(&queue_infos);
    let device = unsafe { instance.create_device(pd, &dc_info, None).expect("device") };
    let queue  = unsafe { device.get_device_queue(0, 0) };
    println!("vkCreateDevice / GetDeviceQueue   -> OK");

    // ── Shader modules.  Three FS: red for pass 1, blue
    // for pass 2 (sentinel colour for the stencil mask),
    // and one shared passthrough VS.
    let vs_spv = build_passthrough_vs();
    let fs_red_spv  = build_constant_color_fs([1.0, 0.0, 0.0, 1.0]); // pass 1
    let fs_blue_spv = build_constant_color_fs([0.0, 0.0, 1.0, 1.0]); // pass 2
    let fs_green_spv = build_constant_color_fs([0.0, 1.0, 0.0, 1.0]);
    let fs_g_words: Vec<u32> = fs_green_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let vs_words: Vec<u32> = vs_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let fs_r_words: Vec<u32> = fs_red_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let fs_b_words: Vec<u32> = fs_blue_spv.chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0],c[1],c[2],c[3]])).collect();
    let vs     = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&vs_words),  None).expect("vs") };
    let fs_red = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&fs_r_words), None).expect("fs_red") };
    let fs_blue = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&fs_b_words), None).expect("fs_blue") };
    let fs_green = unsafe { device.create_shader_module(
        &vk::ShaderModuleCreateInfo::default().code(&fs_g_words), None).expect("fs_green") };
    println!("vkCreateShaderModule x4 (vs + 3 FS) -> OK");

    // ── Vertex buffer.  6 vec3 verts = 72 B (round to 96).
    // Layout:
    //   verts[0..3]  = pass-1 small centre triangle
    //   verts[3..6]  = pass-2 fullscreen NDC triangle
    let vbuf_info = vk::BufferCreateInfo::default()
        .size(192)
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
        let p = vp_map as *mut f32;
        // Full-screen triangles. A(-1,-1) B(3,-1) C(-1,3) has negative
        // area in framebuffer space (y down), so ABC is back-facing under
        // COUNTER_CLOCKWISE and ACB front-facing.
        let tri = |z: f32, front: bool| -> [[f32; 3]; 3] {
            if front {
                [[-1.0, -1.0, z], [-1.0, 3.0, z], [3.0, -1.0, z]]
            } else {
                [[-1.0, -1.0, z], [3.0, -1.0, z], [-1.0, 3.0, z]]
            }
        };
        let mut verts: Vec<[f32; 3]> = Vec::new();
        verts.extend(tri(0.0, true)); // 0: front, z 0
        verts.extend(tri(0.0, false)); // 3: back, z 0
        verts.extend(tri(0.2, true)); // 6: occluder
        verts.extend(tri(0.5, true)); // 9: behind the occluder
        let mut i = 0;
        for v in verts { for f in v { p.add(i).write_unaligned(f); i += 1; } }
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

    // ── Stencil attachment: Vulkan tests stencil only against a
    // stencil attachment, so the pass has a D32_SFLOAT_S8_UINT one,
    // cleared to 0.
    let ds_fmt = vk::Format::D32_SFLOAT_S8_UINT;
    let ds_img = unsafe { device.create_image(
        &vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(ds_fmt)
            .extent(vk::Extent3D { width: W, height: H, depth: 1 })
            .mip_levels(1).array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED),
        None).expect("ds_img") };
    let dsreq = unsafe { device.get_image_memory_requirements(ds_img) };
    let dsmt  = unsafe { find_memory_type(&instance, pd, dsreq.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL) };
    let ds_mem = unsafe { device.allocate_memory(
        &vk::MemoryAllocateInfo::default().allocation_size(dsreq.size).memory_type_index(dsmt),
        None).expect("ds_mem") };
    unsafe { device.bind_image_memory(ds_img, ds_mem, 0).expect("bind ds"); }
    let ds_view = unsafe { device.create_image_view(
        &vk::ImageViewCreateInfo::default()
            .image(ds_img)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(ds_fmt)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
                base_mip_level: 0, level_count: 1,
                base_array_layer: 0, layer_count: 1,
            }),
        None).expect("ds_view") };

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
    let ds_att = vk::AttachmentDescription::default()
        .format(ds_fmt)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::DONT_CARE)
        .stencil_load_op(vk::AttachmentLoadOp::CLEAR)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
    let atts = [color_att, ds_att];
    let ds_ref = vk::AttachmentReference::default()
        .attachment(1)
        .layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
    let color_ref = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let color_refs = [color_ref];
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_refs)
        .depth_stencil_attachment(&ds_ref);
    let subpasses = [subpass];
    let render_pass = unsafe { device.create_render_pass(
        &vk::RenderPassCreateInfo::default()
            .attachments(&atts)
            .subpasses(&subpasses),
        None).expect("render_pass") };
    let fb_atts = [color_view, ds_view];
    let framebuffer = unsafe { device.create_framebuffer(
        &vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(&fb_atts)
            .width(W).height(H).layers(1),
        None).expect("fb") };
    println!("vkCreateRenderPass + Framebuffer  -> OK");

    // ── Graphics pipelines.  Two of them differing only in
    // FS module + depth-stencil state.
    let bindings = [vk::VertexInputBindingDescription {
        binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX,
    }];
    let attrs = [vk::VertexInputAttributeDescription {
        location: 0, binding: 0,
        format: vk::Format::R32G32B32_SFLOAT, offset: 0,
    }];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bindings)
        .vertex_attribute_descriptions(&attrs);
    let pl_info = vk::PipelineLayoutCreateInfo::default();
    let pl = unsafe { device.create_pipeline_layout(&pl_info, None).expect("pl") };

    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let face = |pass_op, depth_fail_op, compare_op, write_mask, reference| vk::StencilOpState {
        fail_op: vk::StencilOp::KEEP,
        pass_op,
        depth_fail_op,
        compare_op,
        compare_mask: 0xff,
        write_mask,
        reference,
    };
    use vk::{CompareOp as C, StencilOp as S};
    // 1. Separate faces.
    let ds_faces = vk::PipelineDepthStencilStateCreateInfo::default()
        .stencil_test_enable(true)
        .front(face(S::REPLACE, S::KEEP, C::ALWAYS, 0x0f, 0x35))
        .back(face(S::INVERT, S::KEEP, C::ALWAYS, 0xff, 0x00));
    // 2. The occluder writes depth only; then depth_fail ZERO behind it.
    let ds_occluder = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(C::ALWAYS);
    let zero_face = face(S::KEEP, S::ZERO, C::ALWAYS, 0xff, 0);
    let ds_zfail = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_compare_op(C::LESS)
        .stencil_test_enable(true)
        .front(zero_face)
        .back(zero_face);
    // 3. Read-back.
    let eq = |r| face(S::KEEP, S::KEEP, C::EQUAL, 0, r);
    let ds_eq_f5 = vk::PipelineDepthStencilStateCreateInfo::default()
        .stencil_test_enable(true).front(eq(0xf5)).back(eq(0xf5));
    let ds_eq_00 = vk::PipelineDepthStencilStateCreateInfo::default()
        .stencil_test_enable(true).front(eq(0x00)).back(eq(0x00));
    use ash::vk::Handle;
    let make_pipeline = |fs_mod: vk::ShaderModule,
                         ds: &vk::PipelineDepthStencilStateCreateInfo<'_>| -> u64 {
        let stage_vs = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main");
        let stage_fs = vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT).module(fs_mod).name(c"main");
        let stages = [stage_vs, stage_fs];
        let cp_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages).vertex_input_state(&vi)
            .rasterization_state(&rs)
            .depth_stencil_state(ds)
            .layout(pl).render_pass(render_pass).subpass(0);
        let ps = unsafe { device.create_graphics_pipelines(
            vk::PipelineCache::null(), &[cp_info], None)
            .map_err(|(_,e)|e).expect("pipelines") };
        ps[0].as_raw()
    };
    let p_faces = make_pipeline(fs_red, &ds_faces);
    let p_occluder = make_pipeline(fs_red, &ds_occluder);
    let p_zfail = make_pipeline(fs_red, &ds_zfail);
    let p_eq_f5 = make_pipeline(fs_green, &ds_eq_f5);
    let p_eq_00 = make_pipeline(fs_blue, &ds_eq_00);
    let pipelines = [p_faces, p_occluder, p_zfail, p_eq_f5, p_eq_00];
    println!("vkCreateGraphicsPipelines x5     -> OK");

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
    let clear = vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] } };
    let ds_clear = vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0xff } };
    let clears = [clear, ds_clear];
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
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32,
                                min_depth: 0.0, max_depth: 1.0 };
        device.cmd_set_viewport(cb, 0, &[vp]);
        let scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D { width: W, height: H },
        };
        device.cmd_set_scissor(cb, 0, &[scissor]);
        device.cmd_bind_vertex_buffers(cb, 0, &[vbuf], &[0]);

        let rect = |x: i32, y: i32, w: u32, h: u32| vk::Rect2D {
            offset: vk::Offset2D { x, y },
            extent: vk::Extent2D { width: w, height: h },
        };
        let bind = |p: u64| device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, vk::Pipeline::from_raw(p));
        // 1. Left half front-facing, right half back-facing.
        bind(p_faces);
        device.cmd_set_scissor(cb, 0, &[rect(0, 0, W / 2, H)]);
        device.cmd_draw(cb, 3, 1, 0, 0);
        device.cmd_set_scissor(cb, 0, &[rect((W / 2) as i32, 0, W / 2, H)]);
        device.cmd_draw(cb, 3, 1, 3, 0);
        // 2. Occluder over rows 4..8, then depth_fail ZERO behind it.
        bind(p_occluder);
        device.cmd_set_scissor(cb, 0, &[rect(0, 4, W, 4)]);
        device.cmd_draw(cb, 3, 1, 6, 0);
        device.cmd_set_scissor(cb, 0, &[rect(0, 0, W, H)]);
        bind(p_zfail);
        device.cmd_draw(cb, 3, 1, 9, 0);
        // 3. Read the stencil back as colour.
        bind(p_eq_f5);
        device.cmd_draw(cb, 3, 1, 0, 0);
        bind(p_eq_00);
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
        device.end_command_buffer(cb).expect("end");
    }
    let cbs_to_submit = [cb];
    let submit = vk::SubmitInfo::default().command_buffers(&cbs_to_submit);
    unsafe { device.queue_submit(queue, &[submit], vk::Fence::null()).expect("submit"); }
    unsafe { device.device_wait_idle().expect("wait_idle"); }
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

    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * W as usize + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    let green = [0u8, 255, 0, 255];
    let blue = [0u8, 0, 255, 255];
    let mut bad = 0;
    for y in 0..H as usize {
        for x in 0..W as usize {
            let band = (4..8).contains(&y);
            let want = if x < W as usize / 2 && !band { green } else { blue };
            let got = px(x, y);
            if got != want {
                if bad < 8 {
                    eprintln!("pixel({x},{y}) = {got:?}, want {want:?}");
                }
                bad += 1;
            }
        }
    }
    println!("pixel(2,1) left -> {:?}, pixel(12,1) right -> {:?}, pixel(2,5) left band -> {:?}",
        px(2, 1), px(12, 1), px(2, 5));
    let ok = bad == 0;

    // ── Cleanup. ────────────────────────────────────────────────
    unsafe {
        device.free_command_buffers(cp, &[cb]);
        device.destroy_command_pool(cp, None);
        device.destroy_buffer(rb, None);
        device.free_memory(rbm, None);
        for p in pipelines {
            device.destroy_pipeline(vk::Pipeline::from_raw(p), None);
        }
        device.destroy_pipeline_layout(pl, None);
        device.destroy_framebuffer(framebuffer, None);
        device.destroy_render_pass(render_pass, None);
        device.destroy_image_view(color_view, None);
        device.destroy_image(color_img, None);
        device.destroy_image_view(ds_view, None);
        device.destroy_image(ds_img, None);
        device.free_memory(ds_mem, None);
        device.free_memory(imem, None);
        device.destroy_buffer(vbuf, None);
        device.free_memory(vmem, None);
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs_red, None);
        device.destroy_shader_module(fs_blue, None);
        device.destroy_shader_module(fs_green, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }
    if ok {
        println!("PASS: front and back stencil ops, a partial write mask and depth_fail ZERO all landed");
        0.into()
    } else {
        eprintln!("FAIL: {bad} pixels wrong");
        1.into()
    }
}
