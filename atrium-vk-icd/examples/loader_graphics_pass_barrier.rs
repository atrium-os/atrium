//! `examples/loader_graphics_pass_barrier`: a barrier inside a render pass
//! orders one draw's fragment-shader storage writes before the next draw's
//! reads, with primitive binning on or off.
//!
//! A 256x256 pass with a self-dependency (fragment shader write to fragment
//! shader read, not by region). Draw 1, a full-screen triangle, stores
//! `y * 256 + x + 1` into a storage buffer at its own pixel and writes no
//! colour. Then `vkCmdPipelineBarrier` with that dependency. Draw 2 reads the
//! buffer at the mirrored pixel `(255 - x, 255 - y)`, which another bin
//! wrote, and writes it to an R32_UINT colour target. Every pixel of the
//! target is read back and must hold its mirror's value: 3 passes.
//!
//! For information only, the same pass without the barrier reports how many
//! pixels read the cleared 0 (a race, so not checked).
//!
//! `PASS_BARRIER_ATTACHMENTS=1` adds the colour output to the barrier's and
//! the dependency's source stages, so the executor must also flush the CB
//! and DB inside the pass (on gfx1036, and wait for that flush).
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel,
    StorageClass,
};

const W: u32 = 256;
const H: u32 = 256;

/// `in vec3 pos (0)`: `gl_Position = vec4(pos, 1)`.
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
    let one = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let pos = b.load(vec3, None, in_pos, None, vec![]).expect("load");
    let x = b.composite_extract(f32_ty, None, pos, vec![0]).expect("x");
    let y = b.composite_extract(f32_ty, None, pos, vec![1]).expect("y");
    let z = b.composite_extract(f32_ty, None, pos, vec![2]).expect("z");
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, one]).expect("vec4");
    let dst = b.access_chain(ptr_out_vec4, None, pv, vec![zero]).expect("chain");
    b.store(dst, pos4, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv]);
    b.module().assemble()
}

/// Draw 1 (`read` false): `buf[y * W + x] = y * W + x + 1`, no colour.
/// Draw 2 (`read` true): `colour = buf[(H - 1 - y) * W + (W - 1 - x)]`.
fn fragment_shader(read: bool) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let rt = b.type_runtime_array(u32_ty);
    b.decorate(rt, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let st = b.type_struct(vec![rt]);
    b.decorate(st, Decoration::Block, vec![]);
    b.member_decorate(st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let buf = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(buf, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(buf, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let p_in4 = b.type_pointer(None, StorageClass::Input, vec4);
    let coord = b.variable(p_in4, None, StorageClass::Input, None);
    b.decorate(coord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let p_out = b.type_pointer(None, StorageClass::Output, u32_ty);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let cw = b.constant_bit32(u32_ty, W);
    let cwm = b.constant_bit32(u32_ty, W - 1);
    let chm = b.constant_bit32(u32_ty, H - 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let fc = b.load(vec4, None, coord, None, vec![]).expect("coord");
    let fx = b.composite_extract(f32_ty, None, fc, vec![0]).expect("x");
    let fy = b.composite_extract(f32_ty, None, fc, vec![1]).expect("y");
    let x = b.convert_f_to_u(u32_ty, None, fx).expect("ux");
    let y = b.convert_f_to_u(u32_ty, None, fy).expect("uy");
    if read {
        let mx = b.i_sub(u32_ty, None, cwm, x).expect("mx");
        let my = b.i_sub(u32_ty, None, chm, y).expect("my");
        let row = b.i_mul(u32_ty, None, my, cw).expect("row");
        let idx = b.i_add(u32_ty, None, row, mx).expect("idx");
        let p = b.access_chain(p_u, None, buf, vec![c0, idx]).expect("chain");
        let v = b.load(u32_ty, None, p, None, vec![]).expect("load");
        b.store(out, v, None, vec![]).expect("store");
    } else {
        let row = b.i_mul(u32_ty, None, y, cw).expect("row");
        let idx = b.i_add(u32_ty, None, row, x).expect("idx");
        let v = b.i_add(u32_ty, None, idx, c1).expect("v");
        let p = b.access_chain(p_u, None, buf, vec![c0, idx]).expect("chain");
        b.store(p, v, None, vec![]).expect("store");
    }
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", if read { vec![coord, buf, out] } else { vec![coord, buf] });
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
        let features = vk::PhysicalDeviceFeatures::default().fragment_stores_and_atomics(true);
        let qi = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&[1.0])];
        let dev = instance
            .create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qi).enabled_features(&features), None)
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
        let (sbuf, _) = buffer(texels * 4, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST, vk::MemoryPropertyFlags::DEVICE_LOCAL);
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
        let attachments = std::env::var("PASS_BARRIER_ATTACHMENTS").is_ok_and(|v| v == "1");
        let (mut src_stages, mut src_access) = (vk::PipelineStageFlags::FRAGMENT_SHADER, vk::AccessFlags::SHADER_WRITE);
        if attachments {
            src_stages |= vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT;
            src_access |= vk::AccessFlags::COLOR_ATTACHMENT_WRITE;
        }
        println!("the barrier's source stages: {src_stages:?}");
        let self_dep = vk::SubpassDependency {
            src_subpass: 0,
            dst_subpass: 0,
            src_stage_mask: src_stages,
            dst_stage_mask: vk::PipelineStageFlags::FRAGMENT_SHADER,
            src_access_mask: src_access,
            dst_access_mask: vk::AccessFlags::SHADER_READ,
            dependency_flags: vk::DependencyFlags::empty(),
        };
        let deps = [self_dep];
        let rp = dev
            .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&subpass).dependencies(&deps), None)
            .expect("render pass");
        let fb = dev
            .create_framebuffer(
                &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&[view]).width(W).height(H).layers(1),
                None,
            )
            .expect("framebuffer");

        let binding = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
        let dsl = dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None).expect("dsl");
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 }];
        let dpool = dev
            .create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)
            .expect("descriptor pool");
        let set = dev
            .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(dpool).set_layouts(&[dsl]))
            .expect("set")[0];
        let binfo = [vk::DescriptorBufferInfo { buffer: sbuf, offset: 0, range: vk::WHOLE_SIZE }];
        dev.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&binfo)],
            &[],
        );
        let layout = dev
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
            .expect("layout");
        let module = |code: &[u32]| dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module");
        let vs = module(&vertex_shader());
        let pipeline = |read: bool| {
            let fs = module(&fragment_shader(read));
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
            let mask = if read { vk::ColorComponentFlags::R } else { vk::ColorComponentFlags::empty() };
            let blend_att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(mask)];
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
        let (write_pipe, read_pipe) = (pipeline(false), pipeline(true));

        // One pass; `barrier` puts the self-dependency's barrier between the
        // draws. The number of pixels that don't hold their mirror's value.
        let run = |barrier: bool| -> Result<usize, String> {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_fill_buffer(cb, sbuf, 0, vk::WHOLE_SIZE, 0);
            let fill = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &fill, &[], &[]);
            let clear = [vk::ClearValue { color: vk::ClearColorValue { uint32: [0xdead_beef; 4] } }];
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
            dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, layout, 0, &[set], &[]);
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, write_pipe);
            dev.cmd_draw(cb, 3, 1, 0, 0);
            if barrier {
                let mb = [vk::MemoryBarrier::default().src_access_mask(src_access).dst_access_mask(vk::AccessFlags::SHADER_READ)];
                dev.cmd_pipeline_barrier(cb, src_stages, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &mb, &[], &[]);
            }
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, read_pipe);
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
                    let want = (H - 1 - y) * W + (W - 1 - x) + 1;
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
            match run(true) {
                Ok(0) => println!("pass {i} with the barrier: every pixel holds its mirror's value"),
                Ok(n) => {
                    println!("pass {i} with the barrier: {n} pixels wrong  WRONG");
                    failed += 1;
                }
                Err(e) => {
                    println!("pass {i} with the barrier: {e}  WRONG");
                    failed += 1;
                }
            }
        }
        match run(false) {
            Ok(n) => println!("without the barrier (not checked): {n} of {} pixels read before the write", W * H),
            Err(e) => println!("without the barrier (not checked): {e}"),
        }
        dev.device_wait_idle().ok();
        if failed == 0 {
            println!("PASS: 3 passes order a draw's fragment storage writes before the next draw's reads across a barrier in the pass");
            std::process::ExitCode::SUCCESS
        } else {
            println!("FAIL: {failed} of 3 passes");
            std::process::ExitCode::FAILURE
        }
    }
}
