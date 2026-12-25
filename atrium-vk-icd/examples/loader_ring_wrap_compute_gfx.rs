//! `examples/loader_ring_wrap_compute_gfx`: compute dispatches and a long
//! render pass in one command buffer, each taking descriptor-table slots, so
//! the executor's shared descriptor ring wraps while both streams hold
//! tables in it: at the pass's first draw (with the dispatches before it
//! still unsubmitted) and inside the pass. Every dispatch and draw rebinds a
//! different set, so each takes a fresh slot.
//!
//! - compute: `d[0] += 1` on buffer A or B, alternating, `n` dispatches
//!   before the pass (n = 250 to 262, so the wrap falls at each alignment)
//!   and 5 after it;
//! - graphics: 300 draws of one triangle reading its colour from UBO X or Y,
//!   alternating, the last from Y.
//!
//! Passes when every count is exact and the triangle's pixel is Y's colour
//! in every submit. A dispatch or draw that read another stream's table
//! would add to the wrong buffer or draw the wrong colour (or fault).

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
    ExecutionModel, FunctionControl, MemoryModel, StorageClass,
};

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

/// FS: reads `Block { vec4 color; }` from a UBO at
/// `(set=0, binding=0)`, writes color to output.
fn build_ubo_color_fs() -> Vec<u8> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void   = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let vec4   = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    // Block { vec4 color; }   --   StorageClass::Uniform
    let block_ty = b.type_struct(vec![vec4]);
    b.decorate(block_ty, Decoration::Block, vec![]);
    b.member_decorate(block_ty, 0, Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let ptr_block = b.type_pointer(None, StorageClass::Uniform, block_ty);
    let ptr_ubo_vec4 = b.type_pointer(None, StorageClass::Uniform, vec4);
    let ubo = b.variable(ptr_block, None, StorageClass::Uniform, None);
    b.decorate(ubo, Decoration::DescriptorSet,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(ubo, Decoration::Binding,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_zero = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let src = b.access_chain(ptr_ubo_vec4, None, ubo, vec![c_zero]).unwrap();
    let color = b.load(vec4, None, src, None, vec![]).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    // Entry-point interface for SPIR-V 1.0/1.3 lists only
    // Input + Output OpVariables.  Uniform-storage `ubo`
    // is NOT in the interface even though it's referenced.
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

/// `buffer B { uint d[]; }; void main() { d[0] += 1; }`
fn build_add_one_cs() -> Vec<u32> {
    use rspirv::dr::Operand::LiteralBit32 as L;
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u = b.type_int(32, 0);
    let fnty = b.type_function(void, vec![]);
    let arr = b.type_runtime_array(u);
    b.decorate(arr, Decoration::ArrayStride, vec![L(4)]);
    let sb = b.type_struct(vec![arr]);
    b.decorate(sb, Decoration::Block, vec![]);
    b.member_decorate(sb, 0, Decoration::Offset, vec![L(0)]);
    let p_sb = b.type_pointer(None, StorageClass::StorageBuffer, sb);
    let p_su = b.type_pointer(None, StorageClass::StorageBuffer, u);
    let ssbo = b.variable(p_sb, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![L(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![L(0)]);
    let zero = b.constant_bit32(u, 0);
    let one = b.constant_bit32(u, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, fnty).unwrap();
    b.begin_block(None).unwrap();
    let dp = b.access_chain(p_su, None, ssbo, vec![zero, zero]).unwrap();
    let d = b.load(u, None, dp, None, vec![]).unwrap();
    let sum = b.i_add(u, None, d, one).unwrap();
    b.store(dp, sum, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
    b.module().assemble()
}

unsafe fn find_memory_type(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    type_filter: u32,
    want: vk::MemoryPropertyFlags,
) -> u32 {
    let mp = instance.get_physical_device_memory_properties(physical);
    for i in 0..mp.memory_type_count {
        if (type_filter & (1u32 << i)) != 0
            && mp.memory_types[i as usize].property_flags.contains(want)
        { return i; }
    }
    panic!("no compatible memory type for filter={type_filter:#b} props={want:?}");
}

const W: u32 = 8;
const H: u32 = 8;
const DRAWS: u32 = 300;
const AFTER: u32 = 5;

struct HostBuf {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    map: *mut u8,
}

unsafe fn host_buf(instance: &ash::Instance, pd: vk::PhysicalDevice, device: &ash::Device, size: u64, usage: vk::BufferUsageFlags) -> HostBuf {
    let buf = device
        .create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE), None)
        .expect("buffer");
    let req = device.get_buffer_memory_requirements(buf);
    let mt = find_memory_type(instance, pd, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT);
    let mem = device
        .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None)
        .expect("memory");
    device.bind_buffer_memory(buf, mem, 0).expect("bind");
    let map = device.map_memory(mem, 0, req.size, vk::MemoryMapFlags::empty()).expect("map") as *mut u8;
    HostBuf { buf, mem, map }
}

/// The executor's stderr (`RING_WRAP_LOG`, run with
/// `ATRIUM_RDNA4_RING_WRAP_LOG=1`), whose `ring-wrap:` lines name each wrap.
/// Unset (as on radv): no check.
fn wrap_log() -> Option<String> {
    std::env::var("RING_WRAP_LOG").ok()
}

fn wrap_log_len() -> u64 {
    wrap_log().and_then(|p| std::fs::metadata(p).ok()).map_or(0, |m| m.len())
}

/// The ring wraps the executor logged since byte `from`, and how many of
/// them had compute open.
fn wraps_with_compute_open(from: u64) -> Option<Result<(usize, usize), String>> {
    use std::io::{Read, Seek, SeekFrom};
    let p = wrap_log()?;
    let mut text = String::new();
    let read = std::fs::File::open(&p).and_then(|mut f| {
        f.seek(SeekFrom::Start(from))?;
        f.read_to_string(&mut text)
    });
    if let Err(e) = read {
        return Some(Err(format!("can't read {p}: {e}")));
    }
    let wraps: Vec<&str> = text.lines().filter(|l| l.contains("ring-wrap:")).collect();
    let open = wraps.iter().filter(|l| l.ends_with("compute open true")).count();
    Some(Ok((wraps.len(), open)))
}

fn main() -> std::process::ExitCode {
    // SAFETY: one device, used from this thread; every object is created
    // before it is recorded and the queue is idle before a mapping is read.
    unsafe {
        let entry = ash::Entry::load().expect("entry");
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let exts = [vk::KHR_PORTABILITY_ENUMERATION_NAME.as_ptr()];
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app_info)
                    .flags(vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR)
                    .enabled_extension_names(&exts),
                None,
            )
            .expect("instance");
        let pd = instance.enumerate_physical_devices().expect("pds")[0];
        let queue_infos = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&[1.0])];
        // robustBufferAccess gives every shader here a descriptor table on
        // our backend (buffer sizes ride in it), so each dispatch and each
        // draw takes one of the ring's 256 slots. Without it a uniform or
        // storage buffer's address goes in user SGPRs and nothing wraps.
        let features = vk::PhysicalDeviceFeatures::default().robust_buffer_access(true);
        let device = instance
            .create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&queue_infos).enabled_features(&features), None)
            .expect("device");
        let queue = device.get_device_queue(0, 0);

        let to_words = |spv: &[u8]| -> Vec<u32> { spv.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect() };
        let vs = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&to_words(&build_passthrough_vs())), None).expect("vs");
        let fs = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&to_words(&build_ubo_color_fs())), None).expect("fs");
        let cs_code = build_add_one_cs();
        let cs = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&cs_code), None).expect("cs");

        let vbuf = host_buf(&instance, pd, &device, 36, vk::BufferUsageFlags::VERTEX_BUFFER);
        let verts: [f32; 9] = [-0.5, -0.5, 0.0, 0.5, -0.5, 0.0, 0.0, 0.5, 0.0];
        for (i, f) in verts.iter().enumerate() {
            (vbuf.map as *mut f32).add(i).write_unaligned(*f);
        }
        let colours: [[f32; 4]; 2] = [[0.0, 0.5, 0.75, 1.0], [1.0, 0.25, 0.0, 1.0]];
        let want_pixel = [255u8, 64, 0, 255];
        let ubos: Vec<HostBuf> = colours
            .iter()
            .map(|c| {
                let b = host_buf(&instance, pd, &device, 16, vk::BufferUsageFlags::UNIFORM_BUFFER);
                for (k, v) in c.iter().enumerate() {
                    (b.map as *mut f32).add(k).write_unaligned(*v);
                }
                b
            })
            .collect();
        let ssbos: Vec<HostBuf> = (0..2).map(|_| host_buf(&instance, pd, &device, 4, vk::BufferUsageFlags::STORAGE_BUFFER)).collect();

        let layout = |ty, stage| {
            let b = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(ty).descriptor_count(1).stage_flags(stage)];
            device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b), None).expect("dsl")
        };
        let g_dsl = layout(vk::DescriptorType::UNIFORM_BUFFER, vk::ShaderStageFlags::FRAGMENT);
        let c_dsl = layout(vk::DescriptorType::STORAGE_BUFFER, vk::ShaderStageFlags::COMPUTE);
        let sizes = [
            vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 2 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 2 },
        ];
        let pool = device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(4).pool_sizes(&sizes), None).expect("pool");
        let sets = device
            .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&[g_dsl, g_dsl, c_dsl, c_dsl]))
            .expect("sets");
        for (i, set) in sets.iter().enumerate() {
            let (buf, ty, range) = if i < 2 { (ubos[i].buf, vk::DescriptorType::UNIFORM_BUFFER, 16) } else { (ssbos[i - 2].buf, vk::DescriptorType::STORAGE_BUFFER, 4) };
            let bi = [vk::DescriptorBufferInfo { buffer: buf, offset: 0, range }];
            device.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(*set).dst_binding(0).descriptor_type(ty).buffer_info(&bi)], &[]);
        }
        let (g_sets, c_sets) = (&sets[..2], &sets[2..]);

        let img = device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC),
                None,
            )
            .expect("image");
        let ireq = device.get_image_memory_requirements(img);
        let imem = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(ireq.size)
                    .memory_type_index(find_memory_type(&instance, pd, ireq.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)),
                None,
            )
            .expect("image memory");
        device.bind_image_memory(img, imem, 0).expect("bind image");
        let sub = vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
        let view = device
            .create_image_view(&vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(vk::Format::R8G8B8A8_UNORM).subresource_range(sub), None)
            .expect("view");
        let atts = [vk::AttachmentDescription::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
        let refs = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
        let subpasses = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&refs)];
        let rp = device.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&atts).subpasses(&subpasses), None).expect("rp");
        let fb = device
            .create_framebuffer(&vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&[view]).width(W).height(H).layers(1), None)
            .expect("fb");
        let g_pl = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[g_dsl]), None).expect("g layout");
        let c_pl = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[c_dsl]), None).expect("c layout");
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
        ];
        let vbind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
        let vattr = [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
        let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vbind).vertex_attribute_descriptions(&vattr);
        // Every state Vulkan requires is given, so the example also runs on radv.
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vps = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
        let dyns = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dyn_state = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyns);
        let gpipe = device
            .create_graphics_pipelines(
                vk::PipelineCache::null(),
                &[vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vi)
                    .input_assembly_state(&ia)
                    .viewport_state(&vps)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .color_blend_state(&cbs)
                    .dynamic_state(&dyn_state)
                    .layout(g_pl)
                    .render_pass(rp)
                    .subpass(0)],
                None,
            )
            .map_err(|(_, e)| e)
            .expect("graphics pipeline")[0];
        let cstage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(cs).name(c"main");
        let cpipe = device
            .create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(cstage).layout(c_pl)], None)
            .map_err(|(_, e)| e)
            .expect("compute pipeline")[0];
        let rb = host_buf(&instance, pd, &device, u64::from(W * H * 4), vk::BufferUsageFlags::TRANSFER_DST);
        let cp = device
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(0).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .expect("pool");
        let cb = device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1)).expect("cb")[0];

        let mut bad = 0;
        // A whole-area clear is a fast clear, and the open compute joins the
        // pass at its first draw. A part area's clear is not, so compute stays
        // open beside the pass while the draws wrap the descriptor ring: the
        // case the shared flush exists for (`ATRIUM_RDNA4_RING_SHARED_FLUSH=0`
        // must fail it).
        // The 300 draws alone take 300 of the ring's 256 descriptor slots, so
        // each submit wraps it inside the pass. The n dispatches before take
        // up to n more (fewer where a cached slot is reused), which brings
        // the first wrap within the first draws. The wrap log check below,
        // not this count, is what shows a wrap came with compute open.
        for part_area in [false, true] {
            let log_from = wrap_log_len();
            for n in 250u32..=262 {
                for s in &ssbos {
                    (s.map as *mut u32).write_unaligned(0);
                }
                std::ptr::write_bytes(rb.map, 0xCD, (W * H * 4) as usize);
                device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
                let dispatch = |i: u32| {
                    device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, c_pl, 0, &[c_sets[(i % 2) as usize]], &[]);
                    device.cmd_dispatch(cb, 1, 1, 1);
                    let mb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
                    device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::COMPUTE_SHADER, vk::PipelineStageFlags::COMPUTE_SHADER, vk::DependencyFlags::empty(), &mb, &[], &[]);
                };
                for i in 0..n {
                    dispatch(i);
                }
                let clears = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0; 4] } }];
                let o = u32::from(part_area);
                let area = vk::Rect2D { offset: vk::Offset2D { x: o as i32, y: o as i32 }, extent: vk::Extent2D { width: W - o, height: H - o } };
                device.cmd_begin_render_pass(cb, &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(area).clear_values(&clears), vk::SubpassContents::INLINE);
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe);
                device.cmd_set_viewport(cb, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }]);
                device.cmd_set_scissor(cb, 0, &[area]);
                device.cmd_bind_vertex_buffers(cb, 0, &[vbuf.buf], &[0]);
                for i in 0..DRAWS {
                    device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, g_pl, 0, &[g_sets[(i % 2) as usize]], &[]);
                    device.cmd_draw(cb, 3, 1, 0, 0);
                }
                device.cmd_end_render_pass(cb);
                let region = vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 })
                    .image_extent(vk::Extent3D { width: W, height: H, depth: 1 });
                device.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, rb.buf, &[region]);
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
                for i in 0..AFTER {
                    dispatch(i);
                }
                let host = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
                device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
                device.end_command_buffer(cb).expect("end");
                device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
                if let Err(e) = device.queue_wait_idle(queue) {
                    println!("n={n}: wait idle failed: {e:?}");
                    bad += 1;
                    break;
                }
                let got_a = (ssbos[0].map as *const u32).read_unaligned();
                let got_b = (ssbos[1].map as *const u32).read_unaligned();
                let want_a = n.div_ceil(2) + AFTER.div_ceil(2);
                let want_b = n / 2 + AFTER / 2;
                let i = ((3 * W + 3) * 4) as usize;
                let px = std::slice::from_raw_parts(rb.map.add(i), 4);
                let ok = got_a == want_a && got_b == want_b && px == want_pixel;
                println!(
                    "{} n={n}: A {got_a} (want {want_a}), B {got_b} (want {want_b}), pixel {px:?} (want {want_pixel:?}){}",
                    if part_area { "part area" } else { "whole area" },
                    if ok { "" } else { "  WRONG" }
                );
                bad += usize::from(!ok);
            }
            match wraps_with_compute_open(log_from) {
                None => {}
                Some(Err(e)) => {
                    println!("{}: {e}  WRONG", if part_area { "part area" } else { "whole area" });
                    bad += 1;
                }
                Some(Ok((all, open))) => {
                    let area = if part_area { "part area" } else { "whole area" };
                    println!("{area}: {all} ring wraps, {open} with compute open");
                    // A run that never wraps a ring can't show the case, so
                    // it says so rather than passing. With the shared flush
                    // on, compute has joined the pass before a draw takes a
                    // slot, so no wrap finds it open; the run with
                    // ATRIUM_RDNA4_RING_SHARED_FLUSH=0 must log some (part
                    // area) and fail.
                    if part_area && all == 0 {
                        println!("{area}: no ring wrap: the case under test was not reached  WRONG");
                        bad += 1;
                    }
                }
            }
        }
        device.device_wait_idle().ok();
        device.destroy_command_pool(cp, None);
        for b in ubos.iter().chain(ssbos.iter()).chain([&vbuf, &rb]) {
            device.unmap_memory(b.mem);
            device.destroy_buffer(b.buf, None);
            device.free_memory(b.mem, None);
        }
        device.destroy_pipeline(gpipe, None);
        device.destroy_pipeline(cpipe, None);
        device.destroy_pipeline_layout(g_pl, None);
        device.destroy_pipeline_layout(c_pl, None);
        device.destroy_framebuffer(fb, None);
        device.destroy_render_pass(rp, None);
        device.destroy_image_view(view, None);
        device.destroy_image(img, None);
        device.free_memory(imem, None);
        device.destroy_descriptor_pool(pool, None);
        device.destroy_descriptor_set_layout(g_dsl, None);
        device.destroy_descriptor_set_layout(c_dsl, None);
        for m in [vs, fs, cs] {
            device.destroy_shader_module(m, None);
        }
        device.destroy_device(None);
        instance.destroy_instance(None);
        if bad == 0 {
            println!("PASS: compute and a {DRAWS}-draw pass sharing the descriptor ring across its wraps, with a whole and a part render area, every count and pixel right");
            0.into()
        } else {
            eprintln!("FAIL: {bad} submits wrong");
            1.into()
        }
    }
}
