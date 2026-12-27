//! `examples/loader_graphics_depth_discard`: a depth-only pass whose pixel
//! shader discards must leave no depth where it discards.
//!
//! A 256x256 D32 target cleared to 1.0, no colour target. A full-screen
//! triangle at 0.5 whose pixel shader (no output) discards some fragments,
//! then a plain one at 0.75 with no pixel shader, over the left half, test
//! LESS, writes on. Every texel is read back: 0.5 where the first draw kept
//! it, else 0.75 on the left and the clear on the right. Cases: a
//! checkerboard (every wave keeps half its lanes: a GPU that ignores the
//! discard writes them all), 8-pixel squares (whole waves discarded beside
//! whole ones kept) and everything discarded; 3 passes each. On gfx1036 the
//! first must fail with `ATRIUM_RDNA2_KILL_EXPORT=0`.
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

/// Which fragments `fragment_shader(case)` discards.
fn discarded(case: u32, x: u32, y: u32) -> bool {
    match case {
        0 => (x ^ y) & 1 != 0,
        1 => (x ^ y) & 8 != 0,
        _ => true,
    }
}

/// No output; discards where [`discarded`] says: `((x ^ y) & mask) != 0`,
/// or, for case 2, `((x | 1) & 1) != 0`.
fn fragment_shader(case: u32) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let bool_ty = b.type_bool();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let p_in4 = b.type_pointer(None, StorageClass::Input, vec4);
    let coord = b.variable(p_in4, None, StorageClass::Input, None);
    b.decorate(coord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let c0 = b.constant_bit32(u32_ty, 0);
    let c1 = b.constant_bit32(u32_ty, 1);
    let mask = b.constant_bit32(u32_ty, if case == 1 { 8 } else { 1 });
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let fc = b.load(vec4, None, coord, None, vec![]).expect("coord");
    let fx = b.composite_extract(f32_ty, None, fc, vec![0]).expect("x");
    let fy = b.composite_extract(f32_ty, None, fc, vec![1]).expect("y");
    let x = b.convert_f_to_u(u32_ty, None, fx).expect("ux");
    let y = b.convert_f_to_u(u32_ty, None, fy).expect("uy");
    let v = if case < 2 {
        b.bitwise_xor(u32_ty, None, x, y).expect("xor")
    } else {
        b.bitwise_or(u32_ty, None, x, c1).expect("or")
    };
    let bits = b.bitwise_and(u32_ty, None, v, mask).expect("and");
    let kill = b.i_not_equal(bool_ty, None, bits, c0).expect("ne");
    let kill_block = b.id();
    let keep_block = b.id();
    b.selection_merge(keep_block, rspirv::spirv::SelectionControl::NONE).expect("merge");
    b.branch_conditional(kill, kill_block, keep_block, vec![]).expect("branch");
    b.begin_block(Some(kill_block)).expect("kill block");
    b.kill().expect("kill");
    b.begin_block(Some(keep_block)).expect("keep block");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![coord]);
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
        let (rbuf, rmem) = buffer(texels * 4, vk::BufferUsageFlags::TRANSFER_DST, host);
        let (vb, vmem) = buffer(72, vk::BufferUsageFlags::VERTEX_BUFFER, host);
        let tri: [f32; 18] = [
            -1.0, -1.0, 0.5, 3.0, -1.0, 0.5, -1.0, 3.0, 0.5, //
            -1.0, -1.0, 0.75, 3.0, -1.0, 0.75, -1.0, 3.0, 0.75,
        ];
        let vp = dev.map_memory(vmem, 0, 72, vk::MemoryMapFlags::empty()).expect("map") as *mut f32;
        std::ptr::copy_nonoverlapping(tri.as_ptr(), vp, 18);
        dev.unmap_memory(vmem);

        let format = vk::Format::D32_SFLOAT;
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
                    .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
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
        let depth_range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::DEPTH,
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
                    .subresource_range(depth_range),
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
        let depth_ref = vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
        let subpass = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .depth_stencil_attachment(&depth_ref)];
        let rp = dev
            .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&subpass), None)
            .expect("render pass");
        let fb = dev
            .create_framebuffer(
                &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&[view]).width(W).height(H).layers(1),
                None,
            )
            .expect("framebuffer");

        let layout = dev
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
            .expect("layout");
        let module = |code: &[u32]| dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module");
        let vs = module(&vertex_shader());
        // `Some(case)`: the discarding shader; `None`: no pixel shader, the
        // left half only.
        let pipeline = |case: Option<u32>| {
            let fs = module(&fragment_shader(case.unwrap_or(0)));
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
            let attrs = [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
            let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&bind).vertex_attribute_descriptions(&attrs);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vpt = [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }];
            let sc = [vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: if case.is_some() { W } else { W / 2 }, height: H } }];
            let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vpt).scissors(&sc);
            let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let ds = vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(true)
                .depth_compare_op(vk::CompareOp::LESS);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(if case.is_some() { &stages[..] } else { &stages[..1] })
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vps)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds)
                .layout(layout)
                .render_pass(rp)
                .subpass(0);
            dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).expect("pipeline")[0]
        };
        let (cut, plain) = ([0, 1, 2].map(|c| pipeline(Some(c))), pipeline(None));

        // One pass, both draws. The number of texels that are wrong.
        let run = |case: u32| -> Result<usize, String> {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            let clear = [vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } }];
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
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, cut[case as usize]);
            dev.cmd_draw(cb, 3, 1, 0, 0);
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, plain);
            dev.cmd_draw(cb, 3, 1, 3, 0);
            dev.cmd_end_render_pass(cb);
            let region = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::DEPTH, mip_level: 0, base_array_layer: 0, layer_count: 1 },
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
                    let want: f32 = if !discarded(case, x, y) { 0.5 } else if x < W / 2 { 0.75 } else { 1.0 };
                    let got = f32::from_bits(map.add((y * W + x) as usize).read_unaligned());
                    if got != want {
                        wrong += 1;
                        first.get_or_insert((x, y, got, want));
                    }
                }
            }
            dev.unmap_memory(rmem);
            if let Some((x, y, got, want)) = first {
                println!("  first wrong ({x},{y}) {got} want {want}");
            }
            Ok(wrong)
        };

        let mut failed = 0;
        for (case, name) in ["checkerboard", "8-pixel squares", "everything"].into_iter().enumerate() {
            for i in 1..=3 {
                match run(case as u32) {
                    Ok(0) => println!("{name} discarded, pass {i}: every texel exact"),
                    Ok(n) => {
                        println!("{name} discarded, pass {i}: {n} of {texels} texels wrong  WRONG");
                        failed += 1;
                    }
                    Err(e) => {
                        println!("{name} discarded, pass {i}: {e}  WRONG");
                        failed += 1;
                    }
                }
            }
        }
        dev.device_wait_idle().ok();
        if failed == 0 {
            println!("PASS: 9 depth-only passes with a discarding pixel shader, every texel exact");
            std::process::ExitCode::SUCCESS
        } else {
            println!("FAIL: {failed} of 9 passes");
            std::process::ExitCode::FAILURE
        }
    }
}
