//! `examples/loader_graphics_set_binding`: two uniform blocks with the
//! same binding number in different sets, read by different stages, each
//! reach their own stage.
//!
//! The vertex shader reads set 2, binding 0: a `vec4` (0.25, 0.25, -0.75,
//! -0.75) that scales and moves the full-screen triangle into the top-left
//! corner, `gl_Position = vec4(pos.xy * u.xy + u.zw, 0, 1)`. The fragment
//! shader reads set 0, binding 0: a `uvec4` whose `.x` (0x1234_5678) it
//! writes to an R32_UINT target cleared to 7. Set 1 is an empty layout.
//! A backend that keys descriptors by binding alone hands one stage the
//! other's block: the triangle lands elsewhere, or the colour is a float's
//! bits. Every pixel off the triangle's diagonal edge is checked, 3 passes.
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel,
    StorageClass,
};

const W: u32 = 128;
const H: u32 = 128;
const COLOUR: u32 = 0x1234_5678;

/// A `Block` struct of one `member` at offset 0, as a Uniform variable at
/// (`set`, `binding`).
fn uniform_block(b: &mut rspirv::dr::Builder, member: u32, set: u32, binding: u32) -> (u32, u32) {
    let st = b.type_struct(vec![member]);
    b.decorate(st, Decoration::Block, vec![]);
    b.member_decorate(st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::Uniform, st);
    let var = b.variable(p_st, None, StorageClass::Uniform, None);
    b.decorate(var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(set)]);
    b.decorate(var, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    let p_m = b.type_pointer(None, StorageClass::Uniform, member);
    (var, p_m)
}

/// `gl_Position = vec4(pos.xy * u.xy + u.zw, 0, 1)`, `u` at set 2, binding 0.
fn vertex_shader() -> Vec<u32> {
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
    let (ubo, p_vec4_u) = uniform_block(&mut b, vec4, 2, 0);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3 = b.type_pointer(None, StorageClass::Input, vec3);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let pv = b.variable(ptr_pv, None, StorageClass::Output, None);
    let zero = b.constant_bit32(i32_ty, 0);
    let fzero = b.constant_bit32(f32_ty, 0);
    let one = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let pos = b.load(vec3, None, in_pos, None, vec![]).expect("load");
    let up = b.access_chain(p_vec4_u, None, ubo, vec![zero]).expect("ubo chain");
    let u = b.load(vec4, None, up, None, vec![]).expect("ubo");
    let mut out = Vec::new();
    for i in 0..2 {
        let p = b.composite_extract(f32_ty, None, pos, vec![i]).expect("p");
        let s = b.composite_extract(f32_ty, None, u, vec![i]).expect("s");
        let o = b.composite_extract(f32_ty, None, u, vec![i + 2]).expect("o");
        let m = b.f_mul(f32_ty, None, p, s).expect("mul");
        out.push(b.f_add(f32_ty, None, m, o).expect("add"));
    }
    let pos4 = b.composite_construct(vec4, None, vec![out[0], out[1], fzero, one]).expect("vec4");
    let dst = b.access_chain(ptr_out_vec4, None, pv, vec![zero]).expect("chain");
    b.store(dst, pos4, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv]);
    b.module().assemble()
}

/// `colour = u.x`, `u` a `uvec4` at set 0, binding 0.
fn fragment_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let uvec4 = b.type_vector(u32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let (ubo, p_uvec4_u) = uniform_block(&mut b, uvec4, 0, 0);
    let p_out = b.type_pointer(None, StorageClass::Output, u32_ty);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let zero = b.constant_bit32(i32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let up = b.access_chain(p_uvec4_u, None, ubo, vec![zero]).expect("ubo chain");
    let u = b.load(uvec4, None, up, None, vec![]).expect("ubo");
    let x = b.composite_extract(u32_ty, None, u, vec![0]).expect("x");
    b.store(out, x, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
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
        let dev = instance
            .create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qi), None)
            .expect("device");
        let queue = dev.get_device_queue(0, 0);
        let pool = dev
            .create_command_pool(&vk::CommandPoolCreateInfo::default().flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .expect("pool");
        let cb = dev
            .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
            .expect("cb")[0];

        let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let buffer = |size: u64, usage: vk::BufferUsageFlags, want: vk::MemoryPropertyFlags| {
            let b = dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).expect("buffer");
            let req = dev.get_buffer_memory_requirements(b);
            let m = dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(&props, req.memory_type_bits, want)),
                    None,
                )
                .expect("memory");
            dev.bind_buffer_memory(b, m, 0).expect("bind");
            (b, m)
        };
        let texels = u64::from(W * H);
        // Set 0's block (the fragment stage's uvec4) and set 2's (the vertex
        // stage's vec4), each 16 bytes in its own buffer.
        let ubo = |words: [u32; 4]| {
            let (b, m) = buffer(16, vk::BufferUsageFlags::UNIFORM_BUFFER, host);
            let p = dev.map_memory(m, 0, 16, vk::MemoryMapFlags::empty()).expect("map ubo") as *mut u32;
            std::ptr::copy_nonoverlapping(words.as_ptr(), p, 4);
            dev.unmap_memory(m);
            b
        };
        let fs_ubo = ubo([COLOUR, 0xdead_0001, 0xdead_0002, 0xdead_0003]);
        let vs_ubo = ubo([0.25f32, 0.25, -0.75, -0.75].map(f32::to_bits));
        let (rbuf, rmem) = buffer(texels * 4, vk::BufferUsageFlags::TRANSFER_DST, host);
        let (vb, vmem) = buffer(36, vk::BufferUsageFlags::VERTEX_BUFFER, host);
        let tri: [f32; 9] = [-1.0, -1.0, 0.0, 3.0, -1.0, 0.0, -1.0, 3.0, 0.0];
        let vp = dev.map_memory(vmem, 0, 36, vk::MemoryMapFlags::empty()).expect("map") as *mut f32;
        std::ptr::copy_nonoverlapping(tri.as_ptr(), vp, 9);
        dev.unmap_memory(vmem);

        let format = vk::Format::R32_UINT;
        let img = dev
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )
            .expect("image");
        let ireq = dev.get_image_memory_requirements(img);
        let imem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(ireq.size)
                    .memory_type_index(memory_type(&props, ireq.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)),
                None,
            )
            .expect("image memory");
        dev.bind_image_memory(img, imem, 0).expect("bind image");
        let color_range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let view = dev
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(color_range),
                None,
            )
            .expect("view");

        let att = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
        let color_ref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&color_ref)];
        let rp = dev
            .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&subpass), None)
            .expect("render pass");
        let fb = dev
            .create_framebuffer(
                &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&[view]).width(W).height(H).layers(1),
                None,
            )
            .expect("framebuffer");

        let layout_for = |stage: Option<vk::ShaderStageFlags>| {
            let binding: Vec<_> = stage
                .into_iter()
                .map(|st| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(0)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .descriptor_count(1)
                        .stage_flags(st)
                })
                .collect();
            dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None).expect("dsl")
        };
        let dsl0 = layout_for(Some(vk::ShaderStageFlags::FRAGMENT));
        let dsl1 = layout_for(None);
        let dsl2 = layout_for(Some(vk::ShaderStageFlags::VERTEX));
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 2 }];
        let dpool = dev
            .create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(3).pool_sizes(&sizes), None)
            .expect("descriptor pool");
        let sets = dev
            .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(dpool).set_layouts(&[dsl0, dsl1, dsl2]))
            .expect("sets");
        for (set, buf) in [(sets[0], fs_ubo), (sets[2], vs_ubo)] {
            let binfo = [vk::DescriptorBufferInfo { buffer: buf, offset: 0, range: 16 }];
            dev.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(&binfo)],
                &[],
            );
        }
        let layout = dev
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl0, dsl1, dsl2]), None)
            .expect("layout");
        let module = |code: &[u32]| dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module");
        let vs = module(&vertex_shader());
        let pipeline = || {
            let fs = module(&fragment_shader());
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
            let attrs = [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&bind).vertex_attribute_descriptions(&attrs);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vpt = [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }];
            let sc = [vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } }];
            let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vpt).scissors(&sc);
            let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let blend_att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::R)];
            let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vps)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .color_blend_state(&blend)
                .layout(layout)
                .render_pass(rp)
                .subpass(0);
            dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).expect("pipeline")[0]
        };
        let pipe = pipeline();

        // One pass, one draw. The number of checked pixels that are wrong.
        let run = || -> Result<usize, String> {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            let clear = [vk::ClearValue { color: vk::ClearColorValue { uint32: [7; 4] } }];
            dev.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(rp)
                    .framebuffer(fb)
                    .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } })
                    .clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            // Sets 0 and 2 only: set 1 is left unbound, as its layout is empty.
            dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[sets[0]], &[]);
            dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 2, &[sets[2]], &[]);
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            dev.cmd_draw(cb, 3, 1, 0, 0);
            dev.cmd_end_render_pass(cb);
            let region = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 },
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
            };
            dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, rbuf, &[region]);
            let hb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &hb, &[], &[]);
            dev.end_command_buffer(cb).map_err(|e| format!("refused at record ({e:?})"))?;
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).map_err(|e| format!("submit {e:?}"))?;
            dev.queue_wait_idle(queue).map_err(|e| format!("wait {e:?}"))?;
            let map = dev.map_memory(rmem, 0, texels * 4, vk::MemoryMapFlags::empty()).expect("map") as *const u32;
            let mut wrong = 0;
            let mut first = None;
            for y in 0..H {
                for x in 0..W {
                    // The triangle (0,0), (W/2,0), (0,H/2): pixel centres with
                    // x + y + 1 < W/2 inside. Two pixels either side of the
                    // edge are left out.
                    let d = (x + y + 1) as i64 - i64::from(W / 2);
                    if d.abs() < 2 {
                        continue;
                    }
                    let want = if d < 0 { COLOUR } else { 7 };
                    let got = map.add((y * W + x) as usize).read_unaligned();
                    if got != want {
                        wrong += 1;
                        first.get_or_insert((x, y, got, want));
                    }
                }
            }
            dev.unmap_memory(rmem);
            if let Some((x, y, got, want)) = first {
                println!("  first wrong ({x},{y}) {got:#x} want {want:#x}");
            }
            Ok(wrong)
        };

        let mut failed = 0;
        for i in 1..=3 {
            match run() {
                Ok(0) => println!("pass {i}: the triangle where set 2 put it, in set 0's colour"),
                Ok(n) => {
                    println!("pass {i}: {n} pixels wrong  WRONG");
                    failed += 1;
                }
                Err(e) => {
                    println!("pass {i}: {e}  WRONG");
                    failed += 1;
                }
            }
        }
        dev.device_wait_idle().ok();
        if failed == 0 {
            println!("PASS: 3 passes, set 0 binding 0 reached the fragment stage and set 2 binding 0 the vertex stage");
            std::process::ExitCode::SUCCESS
        } else {
            println!("FAIL: {failed} of 3 passes");
            std::process::ExitCode::FAILURE
        }
    }
}
