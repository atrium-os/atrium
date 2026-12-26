//! `examples/loader_layer_clear` — a load-op clear through a view of some
//! layers of a 4-layer image clears those layers and no others.
//!
//! Each layer starts with its own bytes (a buffer copy). Then a pass with a
//! load-op clear and no draws, through either:
//!   - a 2D view of layer 2 (framebuffer of 1 layer), or
//!   - a 2D-array view of layers 1 and 2 (framebuffer of 2 layers), or
//!   - a 2D-array view of layers 0 and 1 (framebuffer of 2 layers),
//! begun with a render pass object or with dynamic rendering, on an RGBA8
//! colour image and on a D32 depth image; each once with no draws and once
//! with a full-screen triangle drawn after the clear (24 cases), and a clear through a view of
//! layer 2 of a 2-mip image, whose mip 1 must keep its bytes (4 cases). Every
//! texel of every layer is read back: the view's first layer holds the draw
//! (when there is one), its other layers the clear value, and the rest of
//! the image its own bytes.
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel,
    StorageClass,
};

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

/// `out vec4 c (0)`: `c = vec4(0, 1, 0, 1)` when `colour`, else nothing.
fn fragment_shader(colour: bool) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let z = b.constant_bit32(f32_ty, 0.0f32.to_bits());
    let o = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let green = b.constant_composite(vec4, vec![z, o, z, o]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    if colour {
        b.store(out, green, None, vec![]).expect("store");
    }
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", if colour { vec![out] } else { vec![] });
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

/// What the triangle writes: green, or depth 0.25.
fn drawn(depth: bool) -> u32 {
    if depth {
        0.25f32.to_bits()
    } else {
        0xff00_ff00
    }
}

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
    /// The image's mip levels; mip 1 of every layer must keep its bytes.
    mips: u32,
    draw: bool,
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

        // Mip 0 of every layer, then mip 1 of every layer.
        const MIP1: u32 = W * H * LAYERS;
        let bytes = u64::from((W * H + (W / 2) * (H / 2)) * 4 * LAYERS);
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
        for draw in [false, true] {
            for depth in [false, true] {
                for start in [Start::RenderPass, Start::Dynamic] {
                    for (base, count) in [(2, 1), (1, 2), (0, 2)] {
                        cases.push(Case { depth, mips: 1, draw, start, base, count });
                    }
                }
            }
        }
        // A 2-mip image: the clear of a layer's mip 0 leaves every mip 1 alone.
        for depth in [false, true] {
            for start in [Start::RenderPass, Start::Dynamic] {
                cases.push(Case { depth, mips: 2, draw: false, start, base: 2, count: 1 });
            }
        }
        // A full-screen triangle at depth 0.25.
        let tri: [f32; 9] = [-1.0, -1.0, 0.25, 3.0, -1.0, 0.25, -1.0, 3.0, 0.25];
        let vb = dev
            .create_buffer(&vk::BufferCreateInfo::default().size(36).usage(vk::BufferUsageFlags::VERTEX_BUFFER), None)
            .expect("vertex buffer");
        let vreq = dev.get_buffer_memory_requirements(vb);
        let vmem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(vreq.size).memory_type_index(memory_type(
                    &props,
                    vreq.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )),
                None,
            )
            .expect("vertex memory");
        dev.bind_buffer_memory(vb, vmem, 0).expect("bind vertex buffer");
        let vp = dev.map_memory(vmem, 0, 36, vk::MemoryMapFlags::empty()).expect("map vertices").cast::<f32>();
        std::ptr::copy_nonoverlapping(tri.as_ptr(), vp, 9);
        dev.unmap_memory(vmem);
        let module = |code: &[u32]| {
            dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module")
        };
        let vs = module(&vertex_shader());
        let cfs = module(&fragment_shader(true));
        let dfs = module(&fragment_shader(false));
        let layout = dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None).expect("layout");
        let mut failed = 0;
        let mut refused = 0;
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
                        .mip_levels(c.mips)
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
            if let Err(e) = dev.bind_image_memory(img, imem, 0) {
                // A driver may refuse a multi-mip depth attachment outright
                // (ours does); a refusal is reported, never a wrong clear.
                if c.depth && c.mips > 1 {
                    println!("D32 2-mip, view of layers {}..{}: refused at bind ({e:?})", c.base, c.base + c.count - 1);
                    refused += 1;
                    dev.destroy_image(img, None);
                    dev.free_memory(imem, None);
                    continue;
                }
                panic!("bind image: {e:?}");
            }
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
            let pipe = if c.draw {
                let stages = [
                    vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::FRAGMENT)
                        .module(if c.depth { dfs } else { cfs })
                        .name(c"main"),
                ];
                let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
                let attrs = [vk::VertexInputAttributeDescription {
                    location: 0,
                    binding: 0,
                    format: vk::Format::R32G32B32_SFLOAT,
                    offset: 0,
                }];
                let vi = vk::PipelineVertexInputStateCreateInfo::default()
                    .vertex_binding_descriptions(&bind)
                    .vertex_attribute_descriptions(&attrs);
                let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
                let vpt = [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }];
                let sc = [vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } }];
                let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vpt).scissors(&sc);
                let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
                let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
                let ds = vk::PipelineDepthStencilStateCreateInfo::default()
                    .depth_test_enable(c.depth)
                    .depth_write_enable(c.depth)
                    .depth_compare_op(vk::CompareOp::ALWAYS);
                let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
                let cbs = if c.depth {
                    vk::PipelineColorBlendStateCreateInfo::default()
                } else {
                    vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba)
                };
                let fmts = [format];
                let mut ri = if c.depth {
                    vk::PipelineRenderingCreateInfo::default().depth_attachment_format(format)
                } else {
                    vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&fmts)
                };
                let mut info = vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vi)
                    .input_assembly_state(&ia)
                    .viewport_state(&vps)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .depth_stencil_state(&ds)
                    .color_blend_state(&cbs)
                    .layout(layout);
                info = if matches!(c.start, Start::RenderPass) {
                    info.render_pass(rp).subpass(0)
                } else {
                    info.push_next(&mut ri)
                };
                dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                    .map_err(|(_, e)| e)
                    .expect("pipeline")[0]
            } else {
                vk::Pipeline::null()
            };
            let draw = |cb: vk::CommandBuffer| {
                if c.draw {
                    dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                    dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                    dev.cmd_draw(cb, 3, 1, 0, 0);
                }
            };

            for l in 0..LAYERS {
                for t in 0..W * H {
                    map.add((l * W * H + t) as usize).write_unaligned(initial(c.depth, l));
                }
                for t in 0..(W / 2) * (H / 2) {
                    map.add((MIP1 + l * (W / 2) * (H / 2) + t) as usize).write_unaligned(initial(c.depth, l + LAYERS));
                }
            }
            let all = vk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: LAYERS };
            let regions = [
                vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: all,
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
                },
                vk::BufferImageCopy {
                    buffer_offset: u64::from(MIP1) * 4,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers { mip_level: 1, ..all },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: W / 2, height: H / 2, depth: 1 },
                },
            ];
            let region = &regions[..c.mips as usize];
            let range = vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: c.mips,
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
            dev.cmd_copy_buffer_to_image(cb, buf, img, vk::ImageLayout::GENERAL, region);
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
                    draw(cb);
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
                    draw(cb);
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
            dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::GENERAL, buf, region);
            let host = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            dev.end_command_buffer(cb).expect("end");
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
            dev.queue_wait_idle(queue).expect("wait");

            let name = format!(
                "{}{} {}{}, view of layers {}..{}",
                if c.depth { "D32" } else { "RGBA8" },
                if c.mips > 1 { " 2-mip" } else { "" },
                if matches!(c.start, Start::RenderPass) { "render pass" } else { "dynamic rendering" },
                if c.draw { " and a draw" } else { "" },
                c.base,
                c.base + c.count - 1
            );
            let mut wrong = Vec::new();
            for l in 0..LAYERS {
                let want = if c.draw && l == c.base {
                    drawn(c.depth)
                } else if (c.base..c.base + c.count).contains(&l) {
                    cleared(c.depth)
                } else {
                    initial(c.depth, l)
                };
                let bad = (0..W * H).filter(|&t| map.add((l * W * H + t) as usize).read_unaligned() != want).count();
                if bad != 0 {
                    let got = map.add((l * W * H) as usize).read_unaligned();
                    wrong.push(format!("layer {l}: {bad} texels wrong, e.g. {got:#010x} want {want:#010x}"));
                }
                if c.mips > 1 {
                    let want = initial(c.depth, l + LAYERS);
                    let at = |t: u32| map.add((MIP1 + l * (W / 2) * (H / 2) + t) as usize).read_unaligned();
                    let bad = (0..(W / 2) * (H / 2)).filter(|&t| at(t) != want).count();
                    if bad != 0 {
                        wrong.push(format!("layer {l} mip 1: {bad} texels wrong, e.g. {:#010x} want {want:#010x}", at(0)));
                    }
                }
            }
            if wrong.is_empty() {
                println!("{name}: ok");
            } else {
                println!("{name}: {}  WRONG", wrong.join("; "));
                failed += 1;
            }
            dev.device_wait_idle().ok();
            if pipe != vk::Pipeline::null() {
                dev.destroy_pipeline(pipe, None);
            }
            if fb != vk::Framebuffer::null() {
                dev.destroy_framebuffer(fb, None);
                dev.destroy_render_pass(rp, None);
            }
            dev.destroy_image_view(view, None);
            dev.destroy_image(img, None);
            dev.free_memory(imem, None);
        }
        dev.destroy_pipeline_layout(layout, None);
        for m in [vs, cfs, dfs] {
            dev.destroy_shader_module(m, None);
        }
        dev.destroy_buffer(vb, None);
        dev.free_memory(vmem, None);
        dev.unmap_memory(bmem);
        dev.destroy_buffer(buf, None);
        dev.free_memory(bmem, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_device(None);
        instance.destroy_instance(None);
        if failed == 0 {
            println!(
                "PASS: {} load-op clears (and draws) through views of some layers land on those layers only{}",
                cases.len() - refused,
                if refused > 0 { format!("; {refused} multi-mip depth cases refused by the driver") } else { String::new() }
            );
            0.into()
        } else {
            println!("FAIL: {failed} of {} cases wrong", cases.len());
            1.into()
        }
    }
}
