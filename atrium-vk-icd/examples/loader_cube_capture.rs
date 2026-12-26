//! `examples/loader_cube_capture` — one pass whose colour and depth
//! attachments start at different layers (a cube face drawn with a
//! one-layer depth buffer, a shadow cascade at another layer of a depth
//! array) draws into each at its own layer.
//!
//! A 4-layer RGBA8 colour image with a view of one layer C, and a 4-layer
//! D32 depth image with a view of one layer D (C != D); and a 6-layer
//! cube-compatible colour image with a view of face 4 and a one-layer depth
//! image. Every layer starts with its own bytes (a buffer copy). One pass,
//! begun with a render pass object or with dynamic rendering, clears colour
//! to white and draws a full-screen green triangle at depth 0.25 with LESS:
//!   - depth cleared to 1.0: colour layer C turns green, depth layer D reads
//!     0.25;
//!   - depth loaded, layer D starting at 0.1 and the others at 0.9: the draw
//!     fails the test at layer D, so colour layer C stays white and depth
//!     layer D 0.1 (a pass that read another depth layer would draw green).
//! Every texel of every layer of both images is read back: the other layers
//! keep their bytes. 16 cases; and 2 passes of two layers (colour 2-3, depth
//! 0-1) that only clear, each image at its own layers.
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

const W: u32 = 32;
const H: u32 = 32;
const GREEN: u32 = 0xff00_ff00;
const WHITE: u32 = 0xffff_ffff;

#[derive(Clone, Copy)]
enum Start {
    RenderPass,
    Dynamic,
}

struct Case {
    /// Colour image layers and the colour view's layer.
    c_layers: u32,
    c_layer: u32,
    /// Depth image layers and the depth view's layer.
    d_layers: u32,
    d_layer: u32,
    /// Load the depth (layer D at 0.1) rather than clear it to 1.0.
    load_depth: bool,
    /// The views' (and the pass's) layer count. A pass of 2 layers only
    /// clears (a draw lands at the views' first layer only).
    count: u32,
    start: Start,
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

fn colour_initial(l: u32) -> u32 {
    0x0101_0101 * (0x10 * (l + 1))
}

fn depth_initial(c: &Case, l: u32) -> u32 {
    if l == c.d_layer { 0.1f32 } else { 0.9f32 }.to_bits()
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

        let mut cases = Vec::new();
        for start in [Start::RenderPass, Start::Dynamic] {
            for load_depth in [false, true] {
                for (c_layer, d_layer) in [(2, 0), (1, 3), (3, 1)] {
                    cases.push(Case { c_layers: 4, c_layer, d_layers: 4, d_layer, load_depth, start, count: 1 });
                }
                cases.push(Case { c_layers: 6, c_layer: 4, d_layers: 1, d_layer: 0, load_depth, start, count: 1 });
            }
            // Two layers: colour 2-3, depth 0-1, each cleared at its own.
            cases.push(Case { c_layers: 4, c_layer: 2, d_layers: 4, d_layer: 0, load_depth: false, start, count: 2 });
        }
        // Colour layers, then depth layers, W*H texels each.
        let texels = W * H * (6 + 4);
        let bytes = u64::from(texels) * 4;
        let mkbuf = |size: u64, usage: vk::BufferUsageFlags| {
            let b = dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).expect("buffer");
            let req = dev.get_buffer_memory_requirements(b);
            let m = dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                        &props,
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )),
                    None,
                )
                .expect("buffer memory");
            dev.bind_buffer_memory(b, m, 0).expect("bind buffer");
            (b, m)
        };
        let (buf, bmem) = mkbuf(bytes, vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST);
        let map = dev.map_memory(bmem, 0, bytes, vk::MemoryMapFlags::empty()).expect("map").cast::<u32>();
        let tri: [f32; 9] = [-1.0, -1.0, 0.25, 3.0, -1.0, 0.25, -1.0, 3.0, 0.25];
        let (vb, vmem) = mkbuf(36, vk::BufferUsageFlags::VERTEX_BUFFER);
        let vp = dev.map_memory(vmem, 0, 36, vk::MemoryMapFlags::empty()).expect("map vertices").cast::<f32>();
        std::ptr::copy_nonoverlapping(tri.as_ptr(), vp, 9);
        dev.unmap_memory(vmem);
        let module = |code: &[u32]| {
            dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module")
        };
        let vs = module(&vertex_shader());
        let fs = module(&fragment_shader(true));
        let layout = dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None).expect("layout");
        let cfmt = vk::Format::R8G8B8A8_UNORM;
        let dfmt = vk::Format::D32_SFLOAT;
        let mut failed = 0;
        for c in &cases {
            let mkimg = |format: vk::Format, layers: u32, usage: vk::ImageUsageFlags, cube: bool| {
                let img = dev
                    .create_image(
                        &vk::ImageCreateInfo::default()
                            .flags(if cube { vk::ImageCreateFlags::CUBE_COMPATIBLE } else { vk::ImageCreateFlags::empty() })
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(format)
                            .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                            .mip_levels(1)
                            .array_layers(layers)
                            .samples(vk::SampleCountFlags::TYPE_1)
                            .tiling(vk::ImageTiling::OPTIMAL)
                            .usage(usage | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST)
                            .initial_layout(vk::ImageLayout::UNDEFINED),
                        None,
                    )
                    .expect("image");
                let req = dev.get_image_memory_requirements(img);
                let mem = dev
                    .allocate_memory(
                        &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                            &props,
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::DEVICE_LOCAL,
                        )),
                        None,
                    )
                    .expect("image memory");
                dev.bind_image_memory(img, mem, 0).expect("bind image");
                (img, mem)
            };
            let (cimg, cmem) = mkimg(cfmt, c.c_layers, vk::ImageUsageFlags::COLOR_ATTACHMENT, c.c_layers == 6);
            let (dimg, dmem) = mkimg(dfmt, c.d_layers, vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT, false);
            let mkview = |img: vk::Image, format: vk::Format, aspect: vk::ImageAspectFlags, layer: u32| {
                dev.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(if c.count > 1 { vk::ImageViewType::TYPE_2D_ARRAY } else { vk::ImageViewType::TYPE_2D })
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: aspect,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: layer,
                            layer_count: c.count,
                        }),
                    None,
                )
                .expect("view")
            };
            let cview = mkview(cimg, cfmt, vk::ImageAspectFlags::COLOR, c.c_layer);
            let dview = mkview(dimg, dfmt, vk::ImageAspectFlags::DEPTH, c.d_layer);
            let dload = if c.load_depth { vk::AttachmentLoadOp::LOAD } else { vk::AttachmentLoadOp::CLEAR };
            let (rp, fb) = if matches!(c.start, Start::RenderPass) {
                let att = [
                    vk::AttachmentDescription::default()
                        .format(cfmt)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                        .initial_layout(vk::ImageLayout::GENERAL)
                        .final_layout(vk::ImageLayout::GENERAL),
                    vk::AttachmentDescription::default()
                        .format(dfmt)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .load_op(dload)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                        .initial_layout(vk::ImageLayout::GENERAL)
                        .final_layout(vk::ImageLayout::GENERAL),
                ];
                let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::GENERAL }];
                let dref = vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::GENERAL };
                let sub = [vk::SubpassDescription::default()
                    .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                    .color_attachments(&cref)
                    .depth_stencil_attachment(&dref)];
                let rp = dev
                    .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub), None)
                    .expect("render pass");
                let v = [cview, dview];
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
            let stages = [
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
                vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
            ];
            let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
            let attrs = [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
            let vi = vk::PipelineVertexInputStateCreateInfo::default()
                .vertex_binding_descriptions(&bind)
                .vertex_attribute_descriptions(&attrs);
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let vpt = [vk::Viewport { x: 0.0, y: 0.0, width: W as f32, height: H as f32, min_depth: 0.0, max_depth: 1.0 }];
            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: W, height: H } };
            let sc = [area];
            let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vpt).scissors(&sc);
            let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let ds = vk::PipelineDepthStencilStateCreateInfo::default()
                .depth_test_enable(true)
                .depth_write_enable(true)
                .depth_compare_op(vk::CompareOp::LESS);
            let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
            let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
            let fmts = [cfmt];
            let mut ri = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&fmts).depth_attachment_format(dfmt);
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
            info = if matches!(c.start, Start::RenderPass) { info.render_pass(rp).subpass(0) } else { info.push_next(&mut ri) };
            let pipe = dev
                .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                .map_err(|(_, e)| e)
                .expect("pipeline")[0];

            // Colour layers at 0.., depth layers after the 6 colour slots.
            const DEPTH_AT: u32 = W * H * 6;
            for l in 0..c.c_layers {
                for t in 0..W * H {
                    map.add((l * W * H + t) as usize).write_unaligned(colour_initial(l));
                }
            }
            for l in 0..c.d_layers {
                for t in 0..W * H {
                    map.add((DEPTH_AT + l * W * H + t) as usize).write_unaligned(depth_initial(c, l));
                }
            }
            let region = |aspect: vk::ImageAspectFlags, layers: u32, at: u32| {
                [vk::BufferImageCopy {
                    buffer_offset: u64::from(at) * 4,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers { aspect_mask: aspect, mip_level: 0, base_array_layer: 0, layer_count: layers },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
                }]
            };
            let creg = region(vk::ImageAspectFlags::COLOR, c.c_layers, 0);
            let dreg = region(vk::ImageAspectFlags::DEPTH, c.d_layers, DEPTH_AT);
            let barriers = |src: vk::AccessFlags, dst: vk::AccessFlags, old: vk::ImageLayout| {
                let b = |img: vk::Image, aspect: vk::ImageAspectFlags, layers: u32| {
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(src)
                        .dst_access_mask(dst)
                        .old_layout(old)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(img)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: aspect,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: layers,
                        })
                };
                [b(cimg, vk::ImageAspectFlags::COLOR, c.c_layers), b(dimg, vk::ImageAspectFlags::DEPTH, c.d_layers)]
            };
            let att_access = vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE
                | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ;
            let att_stage = vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS;
            let cclear = vk::ClearValue { color: vk::ClearColorValue { float32: [1.0; 4] } };
            let dclear = vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 } };

            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers(vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE, vk::ImageLayout::UNDEFINED),
            );
            dev.cmd_copy_buffer_to_image(cb, buf, cimg, vk::ImageLayout::GENERAL, &creg);
            dev.cmd_copy_buffer_to_image(cb, buf, dimg, vk::ImageLayout::GENERAL, &dreg);
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                att_stage,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers(vk::AccessFlags::TRANSFER_WRITE, att_access, vk::ImageLayout::GENERAL),
            );
            match c.start {
                Start::RenderPass => {
                    let cv = [cclear, dclear];
                    dev.cmd_begin_render_pass(
                        cb,
                        &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(area).clear_values(&cv),
                        vk::SubpassContents::INLINE,
                    );
                }
                Start::Dynamic => {
                    let ca = [vk::RenderingAttachmentInfo::default()
                        .image_view(cview)
                        .image_layout(vk::ImageLayout::GENERAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(cclear)];
                    let da = vk::RenderingAttachmentInfo::default()
                        .image_view(dview)
                        .image_layout(vk::ImageLayout::GENERAL)
                        .load_op(dload)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(dclear);
                    dev.cmd_begin_rendering(
                        cb,
                        &vk::RenderingInfo::default().render_area(area).layer_count(c.count).color_attachments(&ca).depth_attachment(&da),
                    );
                }
            }
            if c.count == 1 {
                dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
                dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
                dev.cmd_draw(cb, 3, 1, 0, 0);
            }
            match c.start {
                Start::RenderPass => dev.cmd_end_render_pass(cb),
                Start::Dynamic => dev.cmd_end_rendering(cb),
            }
            dev.cmd_pipeline_barrier(
                cb,
                att_stage,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers(att_access, vk::AccessFlags::TRANSFER_READ, vk::ImageLayout::GENERAL),
            );
            dev.cmd_copy_image_to_buffer(cb, cimg, vk::ImageLayout::GENERAL, buf, &creg);
            dev.cmd_copy_image_to_buffer(cb, dimg, vk::ImageLayout::GENERAL, buf, &dreg);
            let host = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            let name = format!(
                "colour layer {} of {}, depth layer {} of {}, {} layer(s), depth {}, {}",
                c.c_layer,
                c.c_layers,
                c.d_layer,
                c.d_layers,
                c.count,
                if c.load_depth { "loaded" } else { "cleared" },
                if matches!(c.start, Start::RenderPass) { "render pass" } else { "dynamic rendering" },
            );
            if let Err(e) = dev.end_command_buffer(cb) {
                println!("{name}: refused at record ({e:?})  WRONG");
                failed += 1;
            } else {
                dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
                dev.queue_wait_idle(queue).expect("wait");
                let mut wrong = Vec::new();
                let mut check = |what: &str, at: u32, want: u32| {
                    let got = |t: u32| map.add((at + t) as usize).read_unaligned();
                    let bad = (0..W * H).filter(|&t| got(t) != want).count();
                    if bad != 0 {
                        wrong.push(format!("{what}: {bad} texels wrong, e.g. {:#010x} want {want:#010x}", got(0)));
                    }
                };
                for l in 0..c.c_layers {
                    let want = if !(c.c_layer..c.c_layer + c.count).contains(&l) {
                        colour_initial(l)
                    } else if c.load_depth || c.count > 1 {
                        WHITE
                    } else {
                        GREEN
                    };
                    check(&format!("colour layer {l}"), l * W * H, want);
                }
                for l in 0..c.d_layers {
                    let want = if c.count > 1 && (c.d_layer..c.d_layer + c.count).contains(&l) {
                        1.0f32.to_bits()
                    } else if l == c.d_layer && !c.load_depth {
                        0.25f32.to_bits()
                    } else {
                        depth_initial(c, l)
                    };
                    check(&format!("depth layer {l}"), DEPTH_AT + l * W * H, want);
                }
                if wrong.is_empty() {
                    println!("{name}: ok");
                } else {
                    println!("{name}: {}  WRONG", wrong.join("; "));
                    failed += 1;
                }
            }
            dev.device_wait_idle().ok();
            dev.destroy_pipeline(pipe, None);
            if fb != vk::Framebuffer::null() {
                dev.destroy_framebuffer(fb, None);
                dev.destroy_render_pass(rp, None);
            }
            dev.destroy_image_view(cview, None);
            dev.destroy_image_view(dview, None);
            for (i, m) in [(cimg, cmem), (dimg, dmem)] {
                dev.destroy_image(i, None);
                dev.free_memory(m, None);
            }
        }
        dev.destroy_pipeline_layout(layout, None);
        dev.destroy_shader_module(vs, None);
        dev.destroy_shader_module(fs, None);
        dev.destroy_buffer(vb, None);
        dev.free_memory(vmem, None);
        dev.unmap_memory(bmem);
        dev.destroy_buffer(buf, None);
        dev.free_memory(bmem, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_device(None);
        instance.destroy_instance(None);
        if failed == 0 {
            println!("PASS: {} passes with colour and depth at different layers draw and test at each one's own layer", cases.len());
            0.into()
        } else {
            println!("FAIL: {failed} of {} cases wrong", cases.len());
            1.into()
        }
    }
}
