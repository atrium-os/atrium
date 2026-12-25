//! `examples/loader_compute_storage_image`: storage images with checked
//! output through the Khronos loader.
//!
//! A 4x4 compute workgroup:
//!
//! ```glsl
//! layout(binding = 0, r32ui) uniform readonly uimage2D src;      // 4x4
//! layout(binding = 1, r32ui) uniform writeonly uimage2DArray dst; // 4x4, 2 layers
//! layout(binding = 2, r32ui) uniform uimage2D counter;            // 1x1
//! void main() {
//!     ivec2 p = ivec2(gl_GlobalInvocationID.xy);
//!     uint v = imageLoad(src, p).x;
//!     imageStore(dst, ivec3(p, 1), uvec4(v * 3u));
//!     imageAtomicAdd(counter, ivec2(0), v);
//! }
//! ```
//!
//! `src` holds `x + 4y + 1`, both `dst` layers start at `0xdeadbeef` and the
//! counter at 0. PASS needs layer 1 to read `3 * (x + 4y + 1)` everywhere,
//! layer 0 to be untouched, and the counter to be `1 + ... + 16 = 136`.

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, StorageClass,
};

const W: u32 = 4;
const SEED: u32 = 0xdead_beef;

fn shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let v2i = b.type_vector(i32_ty, 2);
    let v3i = b.type_vector(i32_ty, 3);
    let v3u = b.type_vector(u32_ty, 3);
    let v4u = b.type_vector(u32_ty, 4);
    let img2d = b.type_image(u32_ty, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::R32ui, None);
    let img2da = b.type_image(u32_ty, Dim::Dim2D, 0, 1, 0, 2, ImageFormat::R32ui, None);
    let p_img2d = b.type_pointer(None, StorageClass::UniformConstant, img2d);
    let p_img2da = b.type_pointer(None, StorageClass::UniformConstant, img2da);
    let p_texel = b.type_pointer(None, StorageClass::Image, u32_ty);
    let p_in_v3u = b.type_pointer(None, StorageClass::Input, v3u);
    let src = b.variable(p_img2d, None, StorageClass::UniformConstant, None);
    let dst = b.variable(p_img2da, None, StorageClass::UniformConstant, None);
    let ctr = b.variable(p_img2d, None, StorageClass::UniformConstant, None);
    for (v, binding) in [(src, 0u32), (dst, 1), (ctr, 2)] {
        b.decorate(v, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    }
    b.decorate(src, Decoration::NonWritable, vec![]);
    b.decorate(dst, Decoration::NonReadable, vec![]);
    let gid = b.variable(p_in_v3u, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let c0i = b.constant_bit32(i32_ty, 0);
    let c1i = b.constant_bit32(i32_ty, 1);
    let c0u = b.constant_bit32(u32_ty, 0);
    let c1u = b.constant_bit32(u32_ty, 1);
    let c3u = b.constant_bit32(u32_ty, 3);
    let zero2 = b.constant_composite(v2i, vec![c0i, c0i]);

    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    let g = b.load(v3u, None, gid, None, vec![]).unwrap();
    let gi = b.bitcast(v3i, None, g).unwrap();
    let p = b.vector_shuffle(v2i, None, gi, gi, vec![0, 1]).unwrap();
    let s_img = b.load(img2d, None, src, None, vec![]).unwrap();
    let texel = b.image_read(v4u, None, s_img, p, None, vec![]).unwrap();
    let v = b.composite_extract(u32_ty, None, texel, vec![0]).unwrap();
    let v3 = b.i_mul(u32_ty, None, v, c3u).unwrap();
    let out = b.composite_construct(v4u, None, vec![v3, v3, v3, v3]).unwrap();
    let px = b.composite_extract(i32_ty, None, p, vec![0]).unwrap();
    let py = b.composite_extract(i32_ty, None, p, vec![1]).unwrap();
    let p3 = b.composite_construct(v3i, None, vec![px, py, c1i]).unwrap();
    let d_img = b.load(img2da, None, dst, None, vec![]).unwrap();
    b.image_write(d_img, p3, out, None, vec![]).unwrap();
    let tp = b.image_texel_pointer(p_texel, None, ctr, zero2, c0u).unwrap();
    // Device scope (1), relaxed.
    b.atomic_i_add(u32_ty, None, tp, c1u, c0u, v).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid]);
    b.execution_mode(main, ExecutionMode::LocalSize, [W, W, 1]);
    b.module().assemble()
}

unsafe fn mem_type(inst: &ash::Instance, pd: vk::PhysicalDevice, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    let mp = inst.get_physical_device_memory_properties(pd);
    (0..mp.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && mp.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

struct Img {
    img: vk::Image,
    view: vk::ImageView,
    mem: vk::DeviceMemory,
}

fn main() -> std::process::ExitCode {
    let entry = unsafe { ash::Entry::load() }.expect("libvulkan");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let inst = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
        .expect("instance");
    let pd = unsafe { inst.enumerate_physical_devices() }.expect("devices")[0];
    let qf = unsafe { inst.get_physical_device_queue_family_properties(pd) }
        .iter()
        .position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE))
        .expect("compute queue") as u32;
    let prio = [1.0f32];
    let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(qf).queue_priorities(&prio)];
    let dev = unsafe { inst.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qci), None) }
        .expect("device");
    let queue = unsafe { dev.get_device_queue(qf, 0) };

    let make_img = |w: u32, h: u32, layers: u32| -> Img {
        unsafe {
            let img = dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::R32_UINT)
                        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                        .mip_levels(1)
                        .array_layers(layers)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC),
                    None,
                )
                .expect("image");
            let req = dev.get_image_memory_requirements(img);
            let mem = dev
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mem_type(&inst, pd, req.memory_type_bits, vk::MemoryPropertyFlags::empty())),
                    None,
                )
                .expect("image memory");
            dev.bind_image_memory(img, mem, 0).expect("bind image");
            let view = dev
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(if layers > 1 { vk::ImageViewType::TYPE_2D_ARRAY } else { vk::ImageViewType::TYPE_2D })
                        .format(vk::Format::R32_UINT)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: layers,
                        }),
                    None,
                )
                .expect("view");
            Img { img, view, mem }
        }
    };
    let src = make_img(W, W, 1);
    let dst = make_img(W, W, 2);
    let ctr = make_img(1, 1, 1);

    // One host-visible buffer: src texels, both dst layers, the counter;
    // read back into the same places.
    let n_src = (W * W) as usize;
    let words = n_src * 3 + 1;
    let bytes = (words * 4) as u64;
    let (buf, bmem) = unsafe {
        let buf = dev
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )
            .expect("buffer");
        let req = dev.get_buffer_memory_requirements(buf);
        let mem = dev
            .allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mem_type(
                    &inst,
                    pd,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )),
                None,
            )
            .expect("buffer memory");
        dev.bind_buffer_memory(buf, mem, 0).expect("bind buffer");
        (buf, mem)
    };
    let map = unsafe { dev.map_memory(bmem, 0, bytes, vk::MemoryMapFlags::empty()) }.expect("map") as *mut u32;
    {
        // SAFETY: the mapping is `words` u32s long and nothing else touches it until the submit.
        let m = unsafe { std::slice::from_raw_parts_mut(map, words) };
        for (i, w) in m.iter_mut().enumerate() {
            *w = if i < n_src { i as u32 + 1 } else if i < 3 * n_src { SEED } else { 0 };
        }
    }

    let code = shader();
    let module = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None) }
        .expect("shader module");
    let binds: Vec<_> = (0..3)
        .map(|i| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        })
        .collect();
    let dsl = unsafe { dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binds), None) }
        .expect("dsl");
    let dsls = [dsl];
    let pl = unsafe { dev.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls), None) }
        .expect("pipeline layout");
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(module)
        .name(c"main");
    let pipe = unsafe {
        dev.create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(pl)], None)
    }
    .map_err(|(_, e)| e)
    .expect("compute pipeline")[0];
    let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: 3 }];
    let pool = unsafe { dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None) }
        .expect("pool");
    let set = unsafe { dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&dsls)) }
        .expect("set")[0];
    let infos: Vec<[vk::DescriptorImageInfo; 1]> = [&src, &dst, &ctr]
        .iter()
        .map(|i| [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: i.view, image_layout: vk::ImageLayout::GENERAL }])
        .collect();
    let writes: Vec<_> = infos
        .iter()
        .enumerate()
        .map(|(b, info)| {
            vk::WriteDescriptorSet::default()
                .dst_set(set)
                .dst_binding(b as u32)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(info)
        })
        .collect();
    unsafe { dev.update_descriptor_sets(&writes, &[]) };

    let cp = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None) }
        .expect("command pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1))
    }
    .expect("command buffer")[0];
    let region = |img: &Img, off: usize, w: u32, layer: u32| {
        (
            img.img,
            vk::BufferImageCopy {
                buffer_offset: (off * 4) as u64,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: layer,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D::default(),
                image_extent: vk::Extent3D { width: w, height: w, depth: 1 },
            },
        )
    };
    let copies = [
        region(&src, 0, W, 0),
        region(&dst, n_src, W, 0),
        region(&dst, 2 * n_src, W, 1),
        region(&ctr, 3 * n_src, 1, 0),
    ];
    let barrier = |cb, from_layout, to_layout, src_access, dst_access, src_stage, dst_stage| unsafe {
        let b: Vec<_> = [&src, &dst, &ctr]
            .iter()
            .map(|i| {
                vk::ImageMemoryBarrier::default()
                    .old_layout(from_layout)
                    .new_layout(to_layout)
                    .src_access_mask(src_access)
                    .dst_access_mask(dst_access)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(i.img)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: vk::REMAINING_ARRAY_LAYERS,
                    })
            })
            .collect();
        dev.cmd_pipeline_barrier(cb, src_stage, dst_stage, vk::DependencyFlags::empty(), &[], &[], &b);
    };
    unsafe {
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
        barrier(
            cb,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
        );
        for (img, r) in &copies {
            dev.cmd_copy_buffer_to_image(cb, buf, *img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, std::slice::from_ref(r));
        }
        barrier(
            cb,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::GENERAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COMPUTE_SHADER,
        );
        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
        dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[set], &[]);
        dev.cmd_dispatch(cb, 1, 1, 1);
        barrier(
            cb,
            vk::ImageLayout::GENERAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::SHADER_WRITE,
            vk::AccessFlags::TRANSFER_READ,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::PipelineStageFlags::TRANSFER,
        );
        for (img, r) in &copies {
            dev.cmd_copy_image_to_buffer(cb, *img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, std::slice::from_ref(r));
        }
        let host = [vk::BufferMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .buffer(buf)
            .size(vk::WHOLE_SIZE)];
        dev.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(),
            &[],
            &host,
            &[],
        );
        dev.end_command_buffer(cb).expect("end");
        let cbs = [cb];
        dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null())
            .expect("submit");
        dev.queue_wait_idle(queue).expect("wait idle");
        dev.invalidate_mapped_memory_ranges(&[vk::MappedMemoryRange::default().memory(bmem).size(vk::WHOLE_SIZE)])
            .expect("invalidate");
    }

    // SAFETY: the queue is idle, so the GPU no longer writes the mapping.
    let m = unsafe { std::slice::from_raw_parts(map, words) };
    let mut bad = 0;
    for i in 0..n_src {
        let (l0, l1) = (m[n_src + i], m[2 * n_src + i]);
        let want = 3 * (i as u32 + 1);
        if l0 != SEED || l1 != want {
            if bad < 8 {
                eprintln!("texel ({}, {}): layer 0 {l0:#x} (want {SEED:#x}), layer 1 {l1} (want {want})", i % W as usize, i / W as usize);
            }
            bad += 1;
        }
        if m[i] != i as u32 + 1 {
            eprintln!("src texel {i} read back {} (want {})", m[i], i + 1);
            bad += 1;
        }
    }
    let counter = m[3 * n_src];
    println!("layer 1 row 0: {:?}; counter {counter} (want 136)", &m[2 * n_src..2 * n_src + W as usize]);
    if counter != 136 {
        bad += 1;
    }

    unsafe {
        dev.destroy_command_pool(cp, None);
        dev.destroy_descriptor_pool(pool, None);
        dev.destroy_pipeline(pipe, None);
        dev.destroy_pipeline_layout(pl, None);
        dev.destroy_descriptor_set_layout(dsl, None);
        dev.destroy_shader_module(module, None);
        for i in [&src, &dst, &ctr] {
            dev.destroy_image_view(i.view, None);
            dev.destroy_image(i.img, None);
            dev.free_memory(i.mem, None);
        }
        dev.unmap_memory(bmem);
        dev.destroy_buffer(buf, None);
        dev.free_memory(bmem, None);
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    if bad == 0 {
        println!("PASS: storage image load, 2D-array store and atomic add, all 16 texels and the counter checked");
        0.into()
    } else {
        eprintln!("FAIL: {bad} storage-image checks wrong");
        1.into()
    }
}
