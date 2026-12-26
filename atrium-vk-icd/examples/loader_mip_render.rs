//! `examples/loader_mip_render` — drawing into a mip above 0 (bloom chains,
//! mip generation) lands in that mip of that layer, inside the render area,
//! and nowhere else.
//!
//! An RGBA8 image of 4 mips (64x48, and 101x61, whose levels round down and
//! whose rows the GPU lays out rounded up) with 1 or 2 layers, and on
//! gfx1036 a tiled one (300x200 and 256x256, with 1 or 3 layers: its mips
//! and layers are SW_64KB_R_X, the smallest mips in the mip tail, placed by
//! the hardware, which XORs the layer into the address). Every
//! texel of every mip and layer starts with its own value (a buffer copy),
//! so a texel copied or drawn to the wrong place shows. Then one
//! pass through a 2D view of mip 1 or 2 of one layer, begun with a render
//! pass object or with dynamic rendering: a load-op clear to white over a
//! render area one texel in from the left and top edges, and in half the
//! cases a full-screen green triangle drawn after it. Every texel of every
//! mip and layer is read back: the render area of the view's mip and layer
//! holds green (drawn) or white, and everything else its own value; 16 tiled
//! draws use mip 0's viewport and scissor, and every other mip must be
//! untouched. 80 cases,
//! and one pass through views of two different mips, which must fail to
//! record (one mip per pass) and leave the device up.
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

const MIPS: u32 = 4;
const GREEN: u32 = 0xff00_ff00;
const WHITE: u32 = 0xffff_ffff;

#[derive(Clone, Copy)]
enum Start {
    RenderPass,
    Dynamic,
}

struct Case {
    w: u32,
    h: u32,
    layers: u32,
    /// The view's mip and layer.
    mip: u32,
    layer: u32,
    draw: bool,
    start: Start,
    /// The draw's viewport and scissor are mip 0's, larger than the level:
    /// nothing may land outside the level (in a tiled chain, another mip).
    wide: bool,
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

/// Mip `m`'s extent: each side shifted down, at least 1.
fn extent(w: u32, h: u32, m: u32) -> (u32, u32) {
    ((w >> m).max(1), (h >> m).max(1))
}

/// Where mip `m` of layer `l` sits in the readback buffer, in texels: every
/// layer of mip 0, then every layer of mip 1, and so on, tightly packed.
fn texel_base(c: &Case, m: u32, l: u32) -> u32 {
    let mut at = 0;
    for k in 0..m {
        let (mw, mh) = extent(c.w, c.h, k);
        at += mw * mh * c.layers;
    }
    let (mw, mh) = extent(c.w, c.h, m);
    at + l * mw * mh
}

/// Texel `(x, y)` of mip `m` of layer `l` at the start: no two texels of an
/// image alike, and none white or green.
fn initial(m: u32, l: u32, x: u32, y: u32) -> u32 {
    m << 28 | l << 24 | y << 12 | x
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
        for (w, h, tiled) in [(64, 48, false), (101, 61, false), (300, 200, true), (256, 256, true)] {
            for (layers, layer) in if tiled { &[(1, 0), (3, 2)][..] } else { &[(1, 0), (2, 1)][..] } {
                let (layers, layer) = (*layers, *layer);
                // A tiled image's mip 3 is in the mip tail.
                for mip in if tiled { &[1, 3][..] } else { &[1, 2][..] } {
                    let mip = *mip;
                    for start in [Start::RenderPass, Start::Dynamic] {
                        for draw in [false, true] {
                            cases.push(Case { w, h, layers, mip, layer, draw, start, wide: false });
                            if tiled && draw {
                                cases.push(Case { w, h, layers, mip, layer, draw, start, wide: true });
                            }
                        }
                    }
                }
            }
        }
        // Every mip of every layer: the texels before a mip past the last.
        let most = cases.iter().map(|c| texel_base(c, MIPS, 0)).max().expect("cases");
        let bytes = u64::from(most) * 4;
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

        // A full-screen triangle.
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
        let fs = module(&fragment_shader(true));
        let layout = dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None).expect("layout");
        let format = vk::Format::R8G8B8A8_UNORM;
        let mut failed = 0;
        for c in &cases {
            let img = dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(format)
                        .extent(vk::Extent3D { width: c.w, height: c.h, depth: 1 })
                        .mip_levels(MIPS)
                        .array_layers(c.layers)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(
                            vk::ImageUsageFlags::COLOR_ATTACHMENT
                                | vk::ImageUsageFlags::TRANSFER_SRC
                                | vk::ImageUsageFlags::TRANSFER_DST,
                        )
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
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: c.mip,
                            level_count: 1,
                            base_array_layer: c.layer,
                            layer_count: 1,
                        }),
                    None,
                )
                .expect("view");
            let (mw, mh) = extent(c.w, c.h, c.mip);
            // One texel in from the left and top edges, to the far edges.
            let area = vk::Rect2D { offset: vk::Offset2D { x: 1, y: 1 }, extent: vk::Extent2D { width: mw - 1, height: mh - 1 } };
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
                let sub = [vk::SubpassDescription::default()
                    .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                    .color_attachments(&aref)];
                let rp = dev
                    .create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub), None)
                    .expect("render pass");
                let v = [view];
                let fb = dev
                    .create_framebuffer(
                        &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&v).width(mw).height(mh).layers(1),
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
                    vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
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
                let (vw, vh) = if c.wide { (c.w, c.h) } else { (mw, mh) };
                let vpt = [vk::Viewport { x: 0.0, y: 0.0, width: vw as f32, height: vh as f32, min_depth: 0.0, max_depth: 1.0 }];
                let sc = [if c.wide { vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: c.w, height: c.h } } } else { area }];
                let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vpt).scissors(&sc);
                let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
                let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
                let ds = vk::PipelineDepthStencilStateCreateInfo::default();
                let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
                let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
                let fmts = [format];
                let mut ri = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&fmts);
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

            let mut regions = Vec::new();
            for m in 0..MIPS {
                let (mw, mh) = extent(c.w, c.h, m);
                for l in 0..c.layers {
                    let base = texel_base(c, m, l);
                    for t in 0..mw * mh {
                        map.add((base + t) as usize).write_unaligned(initial(m, l, t % mw, t / mw));
                    }
                }
                regions.push(vk::BufferImageCopy {
                    buffer_offset: u64::from(texel_base(c, m, 0)) * 4,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: m,
                        base_array_layer: 0,
                        layer_count: c.layers,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D { width: mw, height: mh, depth: 1 },
                });
            }
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: MIPS,
                base_array_layer: 0,
                layer_count: c.layers,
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
            let clear = vk::ClearValue { color: vk::ClearColorValue { float32: [1.0; 4] } };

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
            dev.cmd_copy_buffer_to_image(cb, buf, img, vk::ImageLayout::GENERAL, &regions);
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier(vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::ImageLayout::GENERAL),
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
                    let a = [vk::RenderingAttachmentInfo::default()
                        .image_view(view)
                        .image_layout(vk::ImageLayout::GENERAL)
                        .load_op(vk::AttachmentLoadOp::CLEAR)
                        .store_op(vk::AttachmentStoreOp::STORE)
                        .clear_value(clear)];
                    dev.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&a));
                    draw(cb);
                    dev.cmd_end_rendering(cb);
                }
            }
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barrier(vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::TRANSFER_READ, vk::ImageLayout::GENERAL),
            );
            dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::GENERAL, buf, &regions);
            let host = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            let name = format!(
                "{}x{} {} layer(s), mip {} of layer {}, {}{}",
                c.w,
                c.h,
                c.layers,
                c.mip,
                c.layer,
                if matches!(c.start, Start::RenderPass) { "render pass" } else { "dynamic rendering" },
                if c.wide { " and a draw with mip 0's viewport and scissor" } else if c.draw { " and a draw" } else { "" },
            );
            if let Err(e) = dev.end_command_buffer(cb) {
                println!("{name}: refused at record ({e:?})  WRONG");
                failed += 1;
            } else {
                dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
                dev.queue_wait_idle(queue).expect("wait");
                let mut wrong = Vec::new();
                for m in 0..MIPS {
                    let (w, h) = extent(c.w, c.h, m);
                    for l in 0..c.layers {
                        let base = texel_base(c, m, l);
                        let mut bad = 0;
                        let mut first = None;
                        for y in 0..h {
                            for x in 0..w {
                                let inside = m == c.mip && l == c.layer && x >= 1 && y >= 1;
                                // Outside the render area but inside the
                                // level, a draw's texels are undefined.
                                if c.wide && m == c.mip && l == c.layer && !inside {
                                    continue;
                                }
                                let want = if !inside {
                                    initial(m, l, x, y)
                                } else if c.draw {
                                    GREEN
                                } else {
                                    WHITE
                                };
                                let got = map.add((base + y * w + x) as usize).read_unaligned();
                                if got != want {
                                    bad += 1;
                                    first.get_or_insert((x, y, got, want));
                                }
                            }
                        }
                        if let Some((x, y, got, want)) = first {
                            wrong.push(format!("mip {m} layer {l}: {bad} texels wrong, first ({x},{y}) {got:#010x} want {want:#010x}"));
                        }
                    }
                }
                if wrong.is_empty() {
                    println!("{name}: ok");
                } else {
                    println!("{name}: {}  WRONG", wrong.join("; "));
                    failed += 1;
                }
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
        // One pass through views of two different mips (legal Vulkan the
        // driver does not do yet): the command buffer fails to record, and
        // the device stays up for the next pass.
        let refusal_ok;
        {
            let mk = || {
                let img = dev
                    .create_image(
                        &vk::ImageCreateInfo::default()
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(format)
                            .extent(vk::Extent3D { width: 64, height: 48, depth: 1 })
                            .mip_levels(MIPS)
                            .array_layers(1)
                            .samples(vk::SampleCountFlags::TYPE_1)
                            .tiling(vk::ImageTiling::OPTIMAL)
                            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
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
            let (a, am) = mk();
            let (b, bm) = mk();
            let view = |img: vk::Image, mip: u32| {
                dev.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: mip,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
                .expect("view")
            };
            let (va, vb2) = (view(a, 1), view(b, 2));
            let att = |v: vk::ImageView| {
                vk::RenderingAttachmentInfo::default()
                    .image_view(v)
                    .image_layout(vk::ImageLayout::GENERAL)
                    .load_op(vk::AttachmentLoadOp::CLEAR)
                    .store_op(vk::AttachmentStoreOp::STORE)
                    .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [1.0; 4] } })
            };
            let atts = [att(va), att(vb2)];
            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: 16, height: 12 } };
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_begin_rendering(cb, &vk::RenderingInfo::default().render_area(area).layer_count(1).color_attachments(&atts));
            dev.cmd_end_rendering(cb);
            let refused = dev.end_command_buffer(cb).is_err();
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            // The device still runs an empty submit.
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.end_command_buffer(cb).expect("end");
            let alive = dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).is_ok()
                && dev.queue_wait_idle(queue).is_ok();
            println!(
                "one pass through mips 1 and 2: {} at record, device {}{}",
                if refused { "refused" } else { "recorded" },
                if alive { "up" } else { "lost" },
                if refused && alive { ": ok" } else { "  WRONG" }
            );
            refusal_ok = refused && alive;
            for v in [va, vb2] {
                dev.destroy_image_view(v, None);
            }
            for (i, m) in [(a, am), (b, bm)] {
                dev.destroy_image(i, None);
                dev.free_memory(m, None);
            }
        }
        if !refusal_ok {
            failed += 1;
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
            println!(
                "PASS: {} passes into mips 1 to 3 (linear and tiled) land in that mip's render area only, and a pass through two mips is refused cleanly",
                cases.len()
            );
            0.into()
        } else {
            println!("FAIL: {failed} of {} cases wrong", cases.len() + 1);
            1.into()
        }
    }
}
