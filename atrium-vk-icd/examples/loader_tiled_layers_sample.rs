//! `examples/loader_tiled_layers_sample`: every layer and mip of a layered
//! image reads back what was put there, through 2D, 2D-array and cube views,
//! after an upload, a `vkCmdClearColorImage` of some subresources, and draws
//! into one layer's mip. On gfx1036 the image is tiled `SW_64KB_R_X`, whose
//! swizzle XORs the layer into the address: a layer reached by moving the
//! address, and not by naming it to the GPU, reads another layer's texels.
//!
//! An RGBA8 image 128x128, 3 mips, 7 layers, cube compatible. Texel (x, y)
//! of mip m, layer l holds `(x, y, l << 4 | m, 255)` (a buffer copy per
//! subresource). An 8x8 RGBA8 target samples it with a nearest sampler at
//! `(i + 0.3) / 8` across and down (away from texel edges), at an explicit
//! LOD, and each of its 64 pixels must be the texel there exactly:
//!   - a 2D-array view of all layers, at every (layer, mip): 21 checks;
//!   - a 2D-array view of layers 2..5, at its layers 0 and 2: layers 2 and 4;
//!   - a 2D view of layer 4, and one of layer 5's mips 1..3 (LOD 0 is mip 1);
//!   - cube views of layers 0..6 and 1..7 (BASE_ARRAY counts layers, not
//!     cubes), each face at each mip (the face's texel at (s, t)).
//! Then layer 3's mip 1 and layers 0..2's mip 2 are cleared to (17, 34, 51,
//! 255), and a pass through a view of layer 1's mip 0 and one of layer 4's
//! mip 2 each draws a full-screen (200, 100, 50, 255); the 2D-array view at
//! every (layer, mip) must then show those, and the rest unchanged.
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel, FunctionControl,
    ImageFormat, ImageOperands, MemoryModel, StorageClass,
};

const W: u32 = 128;
const MIPS: u32 = 3;
const LAYERS: u32 = 7;
const T: u32 = 8;
const CLEARED: [u8; 4] = [17, 34, 51, 255];
const DRAWN: [u8; 4] = [200, 100, 50, 255];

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

/// `out vec4 (0) = DRAWN`.
fn constant_shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let p_out = b.type_pointer(None, StorageClass::Output, vec4);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c: Vec<_> = DRAWN.iter().map(|&v| b.constant_bit32(f32_ty, (f32::from(v) / 255.0).to_bits())).collect();
    let k = b.constant_composite(vec4, c);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    b.store(out, k, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Array,
    Flat,
    Cube,
}

/// Samples `tex` (set 0 binding 0) at `uv = (gl_FragCoord.xy - 0.2) / 8`
/// with LOD `pc[0].w`. Array: `vec3(uv, pc[2].x)`. Flat: `uv`. Cube: the
/// direction `pc[0].xyz * (2u - 1) + pc[1].xyz * (2v - 1) + pc[2].xyz`.
fn sample_shader(kind: Kind) -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let u32_ty = b.type_int(32, 0);
    let vec2 = b.type_vector(f32_ty, 2);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let (dim, arrayed) = match kind {
        Kind::Array => (Dim::Dim2D, 1),
        Kind::Flat => (Dim::Dim2D, 0),
        Kind::Cube => (Dim::DimCube, 0),
    };
    let img = b.type_image(f32_ty, dim, 0, arrayed, 0, 1, ImageFormat::Unknown, None);
    let simg = b.type_sampled_image(img);
    let ptr_simg = b.type_pointer(None, StorageClass::UniformConstant, simg);
    let tex = b.variable(ptr_simg, None, StorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let c3 = b.constant_bit32(u32_ty, 3);
    let arr = b.type_array(vec4, c3);
    b.decorate(arr, Decoration::ArrayStride, vec![Operand::LiteralBit32(16)]);
    let block = b.type_struct(vec![arr]);
    b.decorate(block, Decoration::Block, vec![]);
    b.member_decorate(block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_block = b.type_pointer(None, StorageClass::PushConstant, block);
    let p_vec4 = b.type_pointer(None, StorageClass::PushConstant, vec4);
    let pc = b.variable(p_block, None, StorageClass::PushConstant, None);
    let ptr_in_vec4 = b.type_pointer(None, StorageClass::Input, vec4);
    let frag = b.variable(ptr_in_vec4, None, StorageClass::Input, None);
    b.decorate(frag, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let p_out = b.type_pointer(None, StorageClass::Output, vec4);
    let out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let k = |b: &mut rspirv::dr::Builder, v: f32| b.constant_bit32(f32_ty, v.to_bits());
    let off = k(&mut b, 0.2);
    let off2 = b.constant_composite(vec2, vec![off, off]);
    let inv = k(&mut b, 1.0 / T as f32);
    let two = k(&mut b, 2.0);
    let one = k(&mut b, 1.0);
    let ci: Vec<_> = (0..3).map(|i| b.constant_bit32(u32_ty, i)).collect();
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).expect("function");
    b.begin_block(None).expect("block");
    let fc = b.load(vec4, None, frag, None, vec![]).expect("frag");
    let xy = b.vector_shuffle(vec2, None, fc, fc, vec![0, 1]).expect("xy");
    let xy = b.f_sub(vec2, None, xy, off2).expect("sub");
    let uv = b.vector_times_scalar(vec2, None, xy, inv).expect("uv");
    let mut row = |b: &mut rspirv::dr::Builder, i: usize| {
        let p = b.access_chain(p_vec4, None, pc, vec![ci[0], ci[i]]).expect("pc");
        b.load(vec4, None, p, None, vec![]).expect("pc load")
    };
    let r0 = row(&mut b, 0);
    let r1 = row(&mut b, 1);
    let r2 = row(&mut b, 2);
    let lod = b.composite_extract(f32_ty, None, r0, vec![3]).expect("lod");
    let coord = match kind {
        Kind::Flat => uv,
        Kind::Array => {
            let u = b.composite_extract(f32_ty, None, uv, vec![0]).expect("u");
            let v = b.composite_extract(f32_ty, None, uv, vec![1]).expect("v");
            let layer = b.composite_extract(f32_ty, None, r2, vec![0]).expect("layer");
            b.composite_construct(vec3, None, vec![u, v, layer]).expect("coord")
        }
        Kind::Cube => {
            let mut signed = |b: &mut rspirv::dr::Builder, i: u32| {
                let c = b.composite_extract(f32_ty, None, uv, vec![i]).expect("c");
                let t = b.f_mul(f32_ty, None, c, two).expect("2c");
                b.f_sub(f32_ty, None, t, one).expect("2c-1")
            };
            let s = signed(&mut b, 0);
            let t = signed(&mut b, 1);
            let a = b.vector_shuffle(vec3, None, r0, r0, vec![0, 1, 2]).expect("a");
            let bb = b.vector_shuffle(vec3, None, r1, r1, vec![0, 1, 2]).expect("b");
            let c = b.vector_shuffle(vec3, None, r2, r2, vec![0, 1, 2]).expect("c");
            let as_ = b.vector_times_scalar(vec3, None, a, s).expect("as");
            let bt = b.vector_times_scalar(vec3, None, bb, t).expect("bt");
            let d = b.f_add(vec3, None, as_, bt).expect("d");
            b.f_add(vec3, None, d, c).expect("dir")
        }
    };
    let si = b.load(simg, None, tex, None, vec![]).expect("tex");
    let texel = b
        .image_sample_explicit_lod(vec4, None, si, coord, ImageOperands::LOD, vec![Operand::IdRef(lod)])
        .expect("sample");
    b.store(out, texel, None, vec![]).expect("store");
    b.ret().expect("ret");
    b.end_function().expect("end");
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![frag, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble()
}

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

fn level(m: u32) -> u32 {
    (W >> m).max(1)
}

/// The sampled texel for target pixel `i`: `floor((i + 0.3) / 8 * size)`.
fn at(i: u32, size: u32) -> u32 {
    (((i as f32 + 0.3) / T as f32) * size as f32) as u32
}

fn texel(x: u32, y: u32, layer: u32, mip: u32) -> [u8; 4] {
    [x as u8, y as u8, (layer << 4 | mip) as u8, 255]
}

/// Cube face `f`'s direction rows (Vulkan's face order and (s, t) axes):
/// `dir = a * (2s - 1) + b * (2t - 1) + c`.
fn face_rows(f: u32) -> [[f32; 3]; 3] {
    match f {
        0 => [[0.0, 0.0, -1.0], [0.0, -1.0, 0.0], [1.0, 0.0, 0.0]],
        1 => [[0.0, 0.0, 1.0], [0.0, -1.0, 0.0], [-1.0, 0.0, 0.0]],
        2 => [[1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]],
        3 => [[1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, -1.0, 0.0]],
        4 => [[1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0]],
        _ => [[-1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]],
    }
}

fn main() -> std::process::ExitCode {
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
        let buf = dev.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None).expect("buffer");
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
    let image = |w: u32, mips: u32, layers: u32, flags: vk::ImageCreateFlags, usage: vk::ImageUsageFlags| unsafe {
        let img = dev
            .create_image(
                &vk::ImageCreateInfo::default()
                    .flags(flags)
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: w, height: w, depth: 1 })
                    .mip_levels(mips)
                    .array_layers(layers)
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
        img
    };
    let view = |img: vk::Image, ty: vk::ImageViewType, mips: (u32, u32), layers: (u32, u32)| unsafe {
        dev.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(ty)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: mips.0,
                    level_count: mips.1,
                    base_array_layer: layers.0,
                    layer_count: layers.1,
                }),
            None,
        )
        .expect("view")
    };

    let tex = image(
        W,
        MIPS,
        LAYERS,
        vk::ImageCreateFlags::CUBE_COMPATIBLE,
        vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::COLOR_ATTACHMENT,
    );
    let target = image(T, 1, 1, vk::ImageCreateFlags::empty(), vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
    let target_view = view(target, vk::ImageViewType::TYPE_2D, (0, 1), (0, 1));

    // Every subresource's texels, packed mip by mip, layer by layer.
    let mut upload = Vec::new();
    let mut regions = Vec::new();
    for m in 0..MIPS {
        for l in 0..LAYERS {
            regions.push(
                vk::BufferImageCopy::default()
                    .buffer_offset(upload.len() as u64)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: m,
                        base_array_layer: l,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D { width: level(m), height: level(m), depth: 1 }),
            );
            for y in 0..level(m) {
                for x in 0..level(m) {
                    upload.extend_from_slice(&texel(x, y, l, m));
                }
            }
        }
    }
    let (ub, umem) = buffer(upload.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC);
    let (rb, rmem) = buffer(u64::from(T * T * 4), vk::BufferUsageFlags::TRANSFER_DST);
    let (vb, vmem) = buffer(36, vk::BufferUsageFlags::VERTEX_BUFFER);
    unsafe {
        let p = dev.map_memory(umem, 0, upload.len() as u64, vk::MemoryMapFlags::empty()).expect("map");
        std::ptr::copy_nonoverlapping(upload.as_ptr(), p.cast::<u8>(), upload.len());
        dev.unmap_memory(umem);
        let tri: [f32; 9] = [-1.0, -1.0, 0.0, 3.0, -1.0, 0.0, -1.0, 3.0, 0.0];
        let p = dev.map_memory(vmem, 0, 36, vk::MemoryMapFlags::empty()).expect("map");
        std::ptr::copy_nonoverlapping(tri.as_ptr().cast::<u8>(), p.cast::<u8>(), 36);
        dev.unmap_memory(vmem);
    }

    let pool = unsafe {
        dev.create_command_pool(
            &vk::CommandPoolCreateInfo::default()
                .queue_family_index(qf)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
            None,
        )
    }
    .expect("pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))
    }
    .expect("cb")[0];
    let run = |record: &dyn Fn(vk::CommandBuffer)| unsafe {
        dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).expect("reset");
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
        record(cb);
        dev.end_command_buffer(cb).expect("end");
        let cbs = [cb];
        dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null()).expect("submit");
        dev.queue_wait_idle(queue).expect("wait");
    };
    let all = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: MIPS,
        base_array_layer: 0,
        layer_count: LAYERS,
    };
    let barrier = |cb: vk::CommandBuffer, from: vk::ImageLayout, to: vk::ImageLayout| unsafe {
        let b = [vk::ImageMemoryBarrier::default()
            .image(tex)
            .old_layout(from)
            .new_layout(to)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
            .subresource_range(all)];
        dev.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &b,
        );
    };
    run(&|cb| unsafe {
        barrier(cb, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        dev.cmd_copy_buffer_to_image(cb, ub, tex, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &regions);
        barrier(cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    });

    // The sampling pass and its pipelines.
    let att = |load: vk::AttachmentLoadOp, initial: vk::ImageLayout, last: vk::ImageLayout| {
        [vk::AttachmentDescription::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(load)
            .store_op(vk::AttachmentStoreOp::STORE)
            .initial_layout(initial)
            .final_layout(last)]
    };
    let cref = [vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL }];
    let sub = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&cref)];
    let deps = [vk::SubpassDependency::default()
        .src_subpass(0)
        .dst_subpass(vk::SUBPASS_EXTERNAL)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::FRAGMENT_SHADER)
        .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
        .dst_access_mask(vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::SHADER_READ)];
    let render_pass = |a: &[vk::AttachmentDescription]| unsafe {
        dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(a).subpasses(&sub).dependencies(&deps), None)
            .expect("render pass")
    };
    let sample_rp = render_pass(&att(
        vk::AttachmentLoadOp::DONT_CARE,
        vk::ImageLayout::UNDEFINED,
        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
    ));
    let draw_rp = render_pass(&att(
        vk::AttachmentLoadOp::LOAD,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
    ));
    let fb = |rp: vk::RenderPass, v: vk::ImageView, w: u32| unsafe {
        let a = [v];
        dev.create_framebuffer(
            &vk::FramebufferCreateInfo::default().render_pass(rp).attachments(&a).width(w).height(w).layers(1),
            None,
        )
        .expect("framebuffer")
    };
    let sample_fb = fb(sample_rp, target_view, T);
    let sampler = unsafe {
        dev.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .max_lod(vk::LOD_CLAMP_NONE),
            None,
        )
    }
    .expect("sampler");
    let bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    let dsl = unsafe { dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None) }
        .expect("set layout");
    let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 16 }];
    let dpool = unsafe { dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(16).pool_sizes(&sizes), None) }
        .expect("descriptor pool");
    let dsls = [dsl];
    let set_for = |v: vk::ImageView| unsafe {
        let set = dev
            .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(dpool).set_layouts(&dsls))
            .expect("set")[0];
        let ii = [vk::DescriptorImageInfo { sampler, image_view: v, image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL }];
        dev.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii)],
            &[],
        );
        set
    };
    let pcr = [vk::PushConstantRange { stage_flags: vk::ShaderStageFlags::FRAGMENT, offset: 0, size: 48 }];
    let sample_layout = unsafe {
        dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls).push_constant_ranges(&pcr), None)
    }
    .expect("layout");
    let draw_layout = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }.expect("layout");
    let module = |code: &[u32]| unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(code), None).expect("module") };
    let vs = module(&vertex_shader());
    let bind = [vk::VertexInputBindingDescription { binding: 0, stride: 12, input_rate: vk::VertexInputRate::VERTEX }];
    let attrs = [vk::VertexInputAttributeDescription { location: 0, binding: 0, format: vk::Format::R32G32B32_SFLOAT, offset: 0 }];
    let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&bind).vertex_attribute_descriptions(&attrs);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let vps = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let cba = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default();
    let pipeline = |fs: vk::ShaderModule, layout: vk::PipelineLayout, rp: vk::RenderPass| unsafe {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(c"main"),
        ];
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vps)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .depth_stencil_state(&ds)
            .color_blend_state(&cbs)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(rp)
            .subpass(0);
        dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None).map_err(|(_, e)| e).expect("pipeline")[0]
    };
    let pipes = [Kind::Array, Kind::Flat, Kind::Cube].map(|k| pipeline(module(&sample_shader(k)), sample_layout, sample_rp));
    let draw_pipe = pipeline(module(&constant_shader()), draw_layout, draw_rp);
    let set_viewport = |cb: vk::CommandBuffer, w: u32| unsafe {
        dev.cmd_set_viewport(cb, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: w as f32, height: w as f32, min_depth: 0.0, max_depth: 1.0 }]);
        dev.cmd_set_scissor(cb, 0, &[vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: w } }]);
    };

    // One sample of `set` through pipeline `kind` with push rows `pc`.
    let sample = |kind: Kind, set: vk::DescriptorSet, pc: [[f32; 4]; 3]| -> Vec<u8> {
        run(&|cb| unsafe {
            dev.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(sample_rp)
                    .framebuffer(sample_fb)
                    .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: T, height: T } }),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipes[kind as usize]);
            dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, sample_layout, 0, &[set], &[]);
            let bytes: Vec<u8> = pc.iter().flatten().flat_map(|f| f.to_le_bytes()).collect();
            dev.cmd_push_constants(cb, sample_layout, vk::ShaderStageFlags::FRAGMENT, 0, &bytes);
            dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            set_viewport(cb, T);
            dev.cmd_draw(cb, 3, 1, 0, 0);
            dev.cmd_end_render_pass(cb);
            dev.cmd_copy_image_to_buffer(
                cb,
                target,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                rb,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D { width: T, height: T, depth: 1 })],
            );
        });
        let mut out = vec![0u8; (T * T * 4) as usize];
        unsafe {
            let p = dev.map_memory(rmem, 0, u64::from(T * T * 4), vk::MemoryMapFlags::empty()).expect("map");
            std::ptr::copy_nonoverlapping(p.cast::<u8>(), out.as_mut_ptr(), out.len());
            dev.unmap_memory(rmem);
        }
        out
    };
    let mut failed = 0u32;
    let mut checks = 0u32;
    // `want(px, py)` for every target pixel.
    let mut check = |name: &str, got: &[u8], want: &dyn Fn(u32, u32) -> [u8; 4]| {
        checks += 1;
        let mut bad = 0;
        let mut first = None;
        for py in 0..T {
            for px in 0..T {
                let i = ((py * T + px) * 4) as usize;
                let w = want(px, py);
                if got[i..i + 4] != w {
                    bad += 1;
                    first.get_or_insert((px, py, w, [got[i], got[i + 1], got[i + 2], got[i + 3]]));
                }
            }
        }
        if let Some((px, py, w, g)) = first {
            failed += 1;
            println!("FAIL {name}: {bad} of 64 pixels, first ({px},{py}) want {w:?} got {g:?}");
        }
    };
    // The texel at target pixel (px, py) of (layer, mip), after `edits`.
    let edited = |cleared: &[(u32, u32)], drawn: &[(u32, u32)], px: u32, py: u32, l: u32, m: u32| {
        if drawn.contains(&(l, m)) {
            DRAWN
        } else if cleared.contains(&(l, m)) {
            CLEARED
        } else {
            texel(at(px, level(m)), at(py, level(m)), l, m)
        }
    };
    let lod_row = |lod: u32, layer: f32| [[0.0, 0.0, 0.0, lod as f32], [0.0; 4], [layer, 0.0, 0.0, 0.0]];

    let full = view(tex, vk::ImageViewType::TYPE_2D_ARRAY, (0, MIPS), (0, LAYERS));
    let full_set = set_for(full);
    let array_pass = |check: &mut dyn FnMut(&str, &[u8], &dyn Fn(u32, u32) -> [u8; 4]), tag: &str, cleared: &[(u32, u32)], drawn: &[(u32, u32)]| {
        for l in 0..LAYERS {
            for m in 0..MIPS {
                let got = sample(Kind::Array, full_set, lod_row(m, l as f32));
                check(&format!("{tag} array layer {l} mip {m}"), &got, &|px, py| edited(cleared, drawn, px, py, l, m));
            }
        }
    };
    array_pass(&mut check, "upload:", &[], &[]);

    let part = set_for(view(tex, vk::ImageViewType::TYPE_2D_ARRAY, (0, MIPS), (2, 3)));
    for (k, l) in [(0u32, 2u32), (2, 4)] {
        for m in 0..MIPS {
            let got = sample(Kind::Array, part, lod_row(m, k as f32));
            check(&format!("layers 2..5 view, its layer {k} (layer {l}) mip {m}"), &got, &|px, py| {
                texel(at(px, level(m)), at(py, level(m)), l, m)
            });
        }
    }
    let flat4 = set_for(view(tex, vk::ImageViewType::TYPE_2D, (0, MIPS), (4, 1)));
    for m in 0..MIPS {
        let got = sample(Kind::Flat, flat4, lod_row(m, 0.0));
        check(&format!("2D view of layer 4 mip {m}"), &got, &|px, py| texel(at(px, level(m)), at(py, level(m)), 4, m));
    }
    let flat5 = set_for(view(tex, vk::ImageViewType::TYPE_2D, (1, 2), (5, 1)));
    for lod in 0..2 {
        let m = lod + 1;
        let got = sample(Kind::Flat, flat5, lod_row(lod, 0.0));
        check(&format!("2D view of layer 5 mips 1..3, LOD {lod}"), &got, &|px, py| {
            texel(at(px, level(m)), at(py, level(m)), 5, m)
        });
    }
    for base in [0u32, 1] {
        let cube = set_for(view(tex, vk::ImageViewType::CUBE, (0, MIPS), (base, 6)));
        for f in 0..6 {
            for m in 0..MIPS {
                let r = face_rows(f);
                let pc = [[r[0][0], r[0][1], r[0][2], m as f32], [r[1][0], r[1][1], r[1][2], 0.0], [r[2][0], r[2][1], r[2][2], 0.0]];
                let got = sample(Kind::Cube, cube, pc);
                check(&format!("cube from layer {base}, face {f} mip {m}"), &got, &|px, py| {
                    texel(at(px, level(m)), at(py, level(m)), base + f, m)
                });
            }
        }
    }

    // Clears of some subresources, then draws into others.
    let cleared = [(3u32, 1u32), (0, 2), (1, 2), (2, 2)];
    run(&|cb| unsafe {
        barrier(cb, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::ImageLayout::TRANSFER_DST_OPTIMAL);
        let colour = vk::ClearColorValue { float32: CLEARED.map(|v| f32::from(v) / 255.0) };
        let range = |mip: u32, base: u32, count: u32| vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: mip,
            level_count: 1,
            base_array_layer: base,
            layer_count: count,
        };
        dev.cmd_clear_color_image(cb, tex, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &colour, &[range(1, 3, 1), range(2, 0, 3)]);
        barrier(cb, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
    });
    array_pass(&mut check, "cleared:", &cleared, &[]);
    let drawn = [(1u32, 0u32), (4, 2)];
    for &(l, m) in &drawn {
        let v = view(tex, vk::ImageViewType::TYPE_2D, (m, 1), (l, 1));
        let f = fb(draw_rp, v, level(m));
        run(&|cb| unsafe {
            dev.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default().render_pass(draw_rp).framebuffer(f).render_area(vk::Rect2D {
                    offset: vk::Offset2D::default(),
                    extent: vk::Extent2D { width: level(m), height: level(m) },
                }),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, draw_pipe);
            dev.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            set_viewport(cb, level(m));
            dev.cmd_draw(cb, 3, 1, 0, 0);
            dev.cmd_end_render_pass(cb);
        });
    }
    array_pass(&mut check, "drawn:", &cleared, &drawn);

    if failed == 0 {
        println!(
            "PASS: {checks} samplings of a {W}x{W} image of {MIPS} mips and {LAYERS} layers (2D, 2D-array and cube views, after an upload, subresource clears and draws into a layer's mip), every pixel exact"
        );
        std::process::ExitCode::SUCCESS
    } else {
        println!("FAIL: {failed} of {checks} samplings wrong");
        std::process::ExitCode::FAILURE
    }
}
