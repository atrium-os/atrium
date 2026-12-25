//! `examples/loader_graphics_depth_order`: the depth test must pick the
//! nearest surface at every pixel, whatever order the GPU happens to process
//! fragments in.
//!
//! One draw of `QUADS` overlapping rectangles, each at its own depth and
//! with its own id, in a fixed shuffled order, depth test GREATER (reverse
//! Z, cleared to 0) with depth writes, into an R32_UINT target the fragment
//! shader writes the id to. Rectangle edges sit on pixel boundaries, so no
//! pixel centre is on an edge and every pixel has exactly one right answer:
//! the id of the nearest rectangle covering it (or the clear value). The
//! frame is drawn `RUNS` times; every run is compared with the CPU's answer
//! and with the first run. A depth test that loses a write, or a test made
//! against stale depth, shows here as a pixel that changes from run to run.
//!
//! `DEPTH_ORDER_SIZE=WxH` (default 640x360), `DEPTH_ORDER_RUNS` (default 8),
//! `DEPTH_ORDER_QUADS` (default 400).

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
    MemoryModel, StorageClass,
};
const CLEAR_ID: u32 = 0xffff_ffff;

/// A small fixed generator, so every run and every machine draws the same.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }
}

#[derive(Clone, Copy)]
struct Quad {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
    depth: f32,
    id: u32,
}

fn env_or(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// `in vec3 pos (0); in uint id (1); flat out uint quad (0)`:
/// `gl_Position = vec4(pos, 1); quad = id`.
fn vertex_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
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
    let ptr_in_u32 = b.type_pointer(None, StorageClass::Input, u32_ty);
    let ptr_out_u32 = b.type_pointer(None, StorageClass::Output, u32_ty);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let in_id = b.variable(ptr_in_u32, None, StorageClass::Input, None);
    b.decorate(in_id, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    let out_id = b.variable(ptr_out_u32, None, StorageClass::Output, None);
    b.decorate(out_id, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(out_id, Decoration::Flat, vec![]);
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
    let id = b.load(u32_ty, None, in_id, None, vec![]).expect("load id");
    b.store(out_id, id, None, vec![]).expect("store id");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, in_id, out_id, pv]);
    b.module().assemble()
}

/// `flat in uint quad (0); out uint colour (0)`: `colour = quad`.
fn fragment_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in = b.type_pointer(None, StorageClass::Input, u32_ty);
    let ptr_out = b.type_pointer(None, StorageClass::Output, u32_ty);
    let input = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(input, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(input, Decoration::Flat, vec![]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let v = b.load(u32_ty, None, input, None, vec![]).expect("load");
    b.store(out, v, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![input, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

fn memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    want: vk::MemoryPropertyFlags,
) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

fn main() -> std::process::ExitCode {
    let (w, h) = std::env::var("DEPTH_ORDER_SIZE")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((640u32, 360u32));
    let runs = env_or("DEPTH_ORDER_RUNS", 8);
    let nquads = env_or("DEPTH_ORDER_QUADS", 400);

    // Rectangles at distinct depths, drawn in a shuffled order.
    let mut rng = Lcg(0x5eed_1036);
    let mut depths: Vec<u32> = (0..nquads).collect();
    for i in (1..depths.len()).rev() {
        depths.swap(i, rng.below(i as u32 + 1) as usize);
    }
    let quads: Vec<Quad> = (0..nquads)
        .map(|i| {
            let qw = 8 + rng.below(w / 2);
            let qh = 8 + rng.below(h / 2);
            let x0 = rng.below(w - qw.min(w - 1));
            let y0 = rng.below(h - qh.min(h - 1));
            Quad {
                x0,
                y0,
                x1: (x0 + qw).min(w),
                y1: (y0 + qh).min(h),
                // Distinct, well apart in D32: (k + 1) / (n + 2).
                depth: (depths[i as usize] + 1) as f32 / (nquads + 2) as f32,
                id: i,
            }
        })
        .collect();
    let mut want = vec![CLEAR_ID; (w * h) as usize];
    let mut best = vec![0f32; (w * h) as usize];
    for q in &quads {
        for y in q.y0..q.y1 {
            for x in q.x0..q.x1 {
                let i = (y * w + x) as usize;
                if q.depth > best[i] {
                    best[i] = q.depth;
                    want[i] = q.id;
                }
            }
        }
    }
    // Two triangles a rectangle: pos.xyz then the id, 16 bytes a vertex.
    let ndc_x = |px: u32| px as f32 * 2.0 / w as f32 - 1.0;
    let ndc_y = |py: u32| py as f32 * 2.0 / h as f32 - 1.0;
    let mut verts: Vec<u8> = Vec::with_capacity(quads.len() * 6 * 16);
    for q in &quads {
        let c = [(q.x0, q.y0), (q.x1, q.y0), (q.x1, q.y1), (q.x0, q.y0), (q.x1, q.y1), (q.x0, q.y1)];
        for (x, y) in c {
            for f in [ndc_x(x), ndc_y(y), q.depth] {
                verts.extend_from_slice(&f.to_le_bytes());
            }
            verts.extend_from_slice(&q.id.to_le_bytes());
        }
    }

    let entry = unsafe { ash::Entry::load() }.expect("libvulkan");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
    let inst = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .expect("instance");
    let pd = unsafe { inst.enumerate_physical_devices() }.expect("devices")[0];
    let props = unsafe { inst.get_physical_device_memory_properties(pd) };
    let qf = unsafe { inst.get_physical_device_queue_family_properties(pd) }
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
        .expect("graphics queue") as u32;
    let prio = [1.0f32];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let dev = unsafe { inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None) }
        .expect("device");
    let queue = unsafe { dev.get_device_queue(qf, 0) };

    let host = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    let buffer = |size: u64, usage: vk::BufferUsageFlags| unsafe {
        let buf = dev
            .create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)
            .expect("buffer");
        let req = dev.get_buffer_memory_requirements(buf);
        let mem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(memory_type(&props, req.memory_type_bits, host)),
                None,
            )
            .expect("buffer memory");
        dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
        (buf, mem)
    };
    let image = |format: vk::Format, usage: vk::ImageUsageFlags, aspect: vk::ImageAspectFlags| unsafe {
        let img = dev
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage),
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
        let view = dev
            .create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: aspect,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
            .expect("view");
        (img, mem, view)
    };

    let (vb, vmem) = buffer(verts.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER);
    unsafe {
        let p = dev.map_memory(vmem, 0, verts.len() as u64, vk::MemoryMapFlags::empty()).expect("map");
        std::ptr::copy_nonoverlapping(verts.as_ptr(), p.cast::<u8>(), verts.len());
        dev.unmap_memory(vmem);
    }
    let out_bytes = u64::from(w * h * 4);
    let (ob, omem) = buffer(out_bytes, vk::BufferUsageFlags::TRANSFER_DST);
    let colour = image(
        vk::Format::R32_UINT,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageAspectFlags::COLOR,
    );
    let depth = image(
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageAspectFlags::DEPTH,
    );

    let atts = [
        vk::AttachmentDescription::default()
            .format(vk::Format::R32_UINT)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
        vk::AttachmentDescription::default()
            .format(vk::Format::D32_SFLOAT)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
    ];
    let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
    let dref = vk::AttachmentReference { attachment: 1, layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL };
    let sub = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&cref)
        .depth_stencil_attachment(&dref)];
    let deps = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::TRANSFER)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
    let rp = unsafe {
        dev.create_render_pass(
            &vk::RenderPassCreateInfo::default().attachments(&atts).subpasses(&sub).dependencies(&deps),
            None,
        )
    }
    .expect("render pass");
    let views = [colour.2, depth.2];
    let fb = unsafe {
        dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&views).width(w).height(h).layers(1),
            None,
        )
    }
    .expect("framebuffer");
    let (vs_code, fs_code) = (vertex_shader(), fragment_shader());
    let vs = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_code), None) }.expect("vs");
    let fs = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs_code), None) }.expect("fs");
    let layout = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }.expect("layout");
    let stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
    ];
    let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 16, input_rate: vk::VertexInputRate::VERTEX }];
    let attrs = [
        vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 },
        vk::VertexInputAttributeDescription { location: 1, binding: 0, format: vk::Format::R32_UINT, offset: 12 },
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&bind)
        .vertex_attribute_descriptions(&attrs);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp = [vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: h as f32, min_depth: 0.0, max_depth: 1.0 }];
    let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } };
    let sc = [area];
    let vps = vk::PipelineViewportStateCreateInfo::default().viewports(&vp).scissors(&sc);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::GREATER);
    let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::R)];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vps)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cbs)
        .layout(layout)
        .render_pass(rp)
        .subpass(0);
    let pipes = unsafe { dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
        .map_err(|(_, e)| e)
        .expect("pipeline");
    let pipe = pipes[0];
    let pool = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None) }
        .expect("pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
    }
    .expect("command buffer")[0];
    let fence = unsafe { dev.create_fence(&vk::FenceCreateInfo::default(), None) }.expect("fence");

    let clears = [
        vk::ClearValue { color: vk::ClearColorValue { uint32: [CLEAR_ID; 4] } },
        vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
    ];
    let region = [vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: vk::Offset3D::default(),
        image_extent: vk::Extent3D { width: w, height: h, depth: 1 },
    }];
    let mut first: Option<Vec<u32>> = None;
    let (mut wrong_runs, mut changed_runs) = (0u32, 0u32);
    for run in 0..runs {
        unsafe {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            dev.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default().render_pass(rp).framebuffer(fb).render_area(area).clear_values(&clears),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            dev.cmd_draw(cb, nquads * 6, 1, 0, 0);
            dev.cmd_end_render_pass(cb);
            dev.cmd_copy_image_to_buffer(cb, colour.0, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, ob, &region);
            dev.end_command_buffer(cb).expect("end");
            let cbs = [cb];
            dev.reset_fences(&[fence]).expect("reset fence");
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], fence).expect("submit");
            dev.wait_for_fences(&[fence], true, 10_000_000_000).expect("wait");
        }
        let got: Vec<u32> = unsafe {
            let p = dev.map_memory(omem, 0, out_bytes, vk::MemoryMapFlags::empty()).expect("map out");
            let v = std::slice::from_raw_parts(p.cast::<u32>(), (w * h) as usize).to_vec();
            dev.unmap_memory(omem);
            v
        };
        let bad: Vec<usize> = (0..got.len()).filter(|&i| got[i] != want[i]).collect();
        let changed = first.as_ref().map_or(0, |f| f.iter().zip(&got).filter(|(a, b)| a != b).count());
        if !bad.is_empty() {
            wrong_runs += 1;
            let shown: Vec<String> = bad
                .iter()
                .take(4)
                .map(|&i| format!("({}, {}) {:#x} want {:#x}", i as u32 % w, i as u32 / w, got[i], want[i]))
                .collect();
            println!("run {run}: {} of {} pixels wrong, e.g. {}", bad.len(), got.len(), shown.join("; "));
        }
        if changed != 0 {
            changed_runs += 1;
        }
        if first.is_none() {
            first = Some(got);
        }
    }
    unsafe {
        let _ = dev.device_wait_idle();
        dev.destroy_fence(fence, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_pipeline(pipe, None);
        dev.destroy_pipeline_layout(layout, None);
        dev.destroy_shader_module(vs, None);
        dev.destroy_shader_module(fs, None);
        dev.destroy_framebuffer(fb, None);
        dev.destroy_render_pass(rp, None);
        for (img, mem, view) in [colour, depth] {
            dev.destroy_image_view(view, None);
            dev.destroy_image(img, None);
            dev.free_memory(mem, None);
        }
        for (b, m) in [(vb, vmem), (ob, omem)] {
            dev.destroy_buffer(b, None);
            dev.free_memory(m, None);
        }
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    if wrong_runs == 0 {
        println!("PASS: {nquads} overlapping rectangles at {w}x{h}, the nearest at every pixel in all {runs} runs");
        0.into()
    } else {
        println!("FAIL: {wrong_runs} of {runs} runs wrong, {changed_runs} differ from the first");
        1.into()
    }
}
