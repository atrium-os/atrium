//! `examples/loader_compute_depth_upload`: a D32_SFLOAT image uploaded with
//! a different value in every texel reads back exactly through a shader.
//!
//! The 200x136 image spans four 64 KiB depth tiles (128x128 texels each
//! at 4 bytes), so a wrong tile swizzle in the upload moves texels. Texel
//! (x, y) holds `(x + y * W + 1) / 32768`, exact in f32 and inside [0, 1].
//! A compute shader `texelFetch`es every texel into a buffer (the
//! hardware's own depth addressing), and `vkCmdCopyImageToBuffer` reads it
//! back too. PASS needs both to match the upload bit for bit.

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::Operand;
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, MemoryModel, StorageClass,
};

const W: u32 = 200;
const H: u32 = 136;

fn shader() -> Vec<u32> {
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let fn_ty = b.type_function(void, vec![]);
    let u32_ty = b.type_int(32, 0);
    let i32_ty = b.type_int(32, 1);
    let f32_ty = b.type_float(32, None);
    let v2i = b.type_vector(i32_ty, 2);
    let v3u = b.type_vector(u32_ty, 3);
    let v4f = b.type_vector(f32_ty, 4);
    let tex = b.type_image(f32_ty, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let p_tex = b.type_pointer(None, StorageClass::UniformConstant, tex);
    let rt = b.type_runtime_array(f32_ty);
    b.decorate(rt, Decoration::ArrayStride, vec![Operand::LiteralBit32(4)]);
    let st = b.type_struct(vec![rt]);
    b.decorate(st, Decoration::Block, vec![]);
    b.member_decorate(st, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_f = b.type_pointer(None, StorageClass::StorageBuffer, f32_ty);
    let p_in = b.type_pointer(None, StorageClass::Input, v3u);
    let t = b.variable(p_tex, None, StorageClass::UniformConstant, None);
    let out = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    for (v, binding) in [(t, 0u32), (out, 1)] {
        b.decorate(v, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(v, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    }
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);
    let c0i = b.constant_bit32(i32_ty, 0);
    let cw = b.constant_bit32(u32_ty, W);
    let main = b.begin_function(void, None, FunctionControl::NONE, fn_ty).unwrap();
    b.begin_block(None).unwrap();
    let g = b.load(v3u, None, gid, None, vec![]).unwrap();
    let gx = b.composite_extract(u32_ty, None, g, vec![0]).unwrap();
    let gy = b.composite_extract(u32_ty, None, g, vec![1]).unwrap();
    let xi = b.bitcast(i32_ty, None, gx).unwrap();
    let yi = b.bitcast(i32_ty, None, gy).unwrap();
    let p = b.composite_construct(v2i, None, vec![xi, yi]).unwrap();
    let img = b.load(tex, None, t, None, vec![]).unwrap();
    let texel = b.image_fetch(v4f, None, img, p, Some(rspirv::spirv::ImageOperands::LOD), vec![Operand::IdRef(c0i)]).unwrap();
    let d = b.composite_extract(f32_ty, None, texel, vec![0]).unwrap();
    let row = b.i_mul(u32_ty, None, gy, cw).unwrap();
    let idx = b.i_add(u32_ty, None, row, gx).unwrap();
    let dst = b.access_chain(p_f, None, out, vec![c0i, idx]).unwrap();
    b.store(dst, d, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![gid]);
    b.execution_mode(main, ExecutionMode::LocalSize, [8, 8, 1]);
    b.module().assemble()
}

unsafe fn mem_type(inst: &ash::Instance, pd: vk::PhysicalDevice, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    let mp = inst.get_physical_device_memory_properties(pd);
    (0..mp.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && mp.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

fn value(i: usize) -> f32 {
    (i as f32 + 1.0) / 32768.0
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
    let n = (W * H) as usize;
    let bytes = (n * 4) as u64;

    let (img, img_mem, view) = unsafe {
        let img = dev
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::D32_SFLOAT)
                    .extent(vk::Extent3D { width: W, height: H, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC),
                None,
            )
            .expect("depth image");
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
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::D32_SFLOAT)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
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
    // Three host-visible buffers: upload, shader output, copy readback.
    let make_buf = |usage: vk::BufferUsageFlags| unsafe {
        let buf = dev.create_buffer(&vk::BufferCreateInfo::default().size(bytes).usage(usage), None).expect("buffer");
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
        let map = dev.map_memory(mem, 0, bytes, vk::MemoryMapFlags::empty()).expect("map") as *mut f32;
        (buf, mem, map)
    };
    let up = make_buf(vk::BufferUsageFlags::TRANSFER_SRC);
    let out = make_buf(vk::BufferUsageFlags::STORAGE_BUFFER);
    let back = make_buf(vk::BufferUsageFlags::TRANSFER_DST);
    // SAFETY: each mapping is `n` f32s and the GPU has not been given the buffers yet.
    unsafe {
        let u = std::slice::from_raw_parts_mut(up.2, n);
        for (i, v) in u.iter_mut().enumerate() {
            *v = value(i);
        }
        std::slice::from_raw_parts_mut(out.2, n).fill(-1.0);
        std::slice::from_raw_parts_mut(back.2, n).fill(-1.0);
    }

    let code = shader();
    let module = unsafe { dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None) }
        .expect("shader module");
    let binds = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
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
    let sizes = [
        vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1 },
        vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
    ];
    let pool = unsafe { dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None) }
        .expect("pool");
    let set = unsafe { dev.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&dsls)) }
        .expect("set")[0];
    let ii = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: view, image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL }];
    let bi = [vk::DescriptorBufferInfo { buffer: out.0, offset: 0, range: vk::WHOLE_SIZE }];
    let writes = [
        vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&ii),
        vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi),
    ];
    unsafe { dev.update_descriptor_sets(&writes, &[]) };

    let cp = unsafe { dev.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(qf), None) }
        .expect("command pool");
    let cb = unsafe {
        dev.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1))
    }
    .expect("command buffer")[0];
    let region = [vk::BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::DEPTH,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: vk::Offset3D::default(),
        image_extent: vk::Extent3D { width: W, height: H, depth: 1 },
    }];
    let barrier = |from, to, sa, da, ss, ds| unsafe {
        let b = [vk::ImageMemoryBarrier::default()
            .old_layout(from)
            .new_layout(to)
            .src_access_mask(sa)
            .dst_access_mask(da)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::DEPTH,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            })];
        dev.cmd_pipeline_barrier(cb, ss, ds, vk::DependencyFlags::empty(), &[], &[], &b);
    };
    unsafe {
        dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
        barrier(
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
        );
        dev.cmd_copy_buffer_to_image(cb, up.0, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &region);
        barrier(
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COMPUTE_SHADER,
        );
        dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
        dev.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[set], &[]);
        dev.cmd_dispatch(cb, W / 8, H / 8, 1);
        barrier(
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            vk::AccessFlags::SHADER_READ,
            vk::AccessFlags::TRANSFER_READ,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::PipelineStageFlags::TRANSFER,
        );
        dev.cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, back.0, &region);
        let host = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ)];
        dev.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(),
            &host,
            &[],
            &[],
        );
        dev.end_command_buffer(cb).expect("end");
        let cbs = [cb];
        dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cbs)], vk::Fence::null())
            .expect("submit");
        dev.queue_wait_idle(queue).expect("wait idle");
        dev.invalidate_mapped_memory_ranges(&[
            vk::MappedMemoryRange::default().memory(out.1).size(vk::WHOLE_SIZE),
            vk::MappedMemoryRange::default().memory(back.1).size(vk::WHOLE_SIZE),
        ])
        .expect("invalidate");
    }

    // SAFETY: the queue is idle, so the GPU no longer writes the mappings.
    let (fetched, copied) = unsafe { (std::slice::from_raw_parts(out.2, n), std::slice::from_raw_parts(back.2, n)) };
    let check = |name: &str, got: &[f32]| -> usize {
        let mut bad = 0;
        for (i, g) in got.iter().enumerate() {
            if g.to_bits() != value(i).to_bits() {
                if bad < 6 {
                    let found = (0..n).find(|&j| value(j).to_bits() == g.to_bits());
                    eprintln!(
                        "{name}: texel ({}, {}) = {g} (want {}); that value belongs at {:?}",
                        i % W as usize,
                        i / W as usize,
                        value(i),
                        found.map(|j| (j % W as usize, j / W as usize))
                    );
                }
                bad += 1;
            }
        }
        println!("{name}: {} of {n} texels exact", n - bad);
        bad
    };
    let bad_fetch = check("shader texelFetch", fetched);
    let bad_copy = check("copy to buffer", copied);

    unsafe {
        dev.destroy_command_pool(cp, None);
        dev.destroy_descriptor_pool(pool, None);
        dev.destroy_pipeline(pipe, None);
        dev.destroy_pipeline_layout(pl, None);
        dev.destroy_descriptor_set_layout(dsl, None);
        dev.destroy_shader_module(module, None);
        dev.destroy_image_view(view, None);
        dev.destroy_image(img, None);
        dev.free_memory(img_mem, None);
        for b in [&up, &out, &back] {
            dev.unmap_memory(b.1);
            dev.destroy_buffer(b.0, None);
            dev.free_memory(b.1, None);
        }
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    if bad_fetch == 0 && bad_copy == 0 {
        println!("PASS: a {W}x{H} D32 upload reads back exactly, by texelFetch and by copy");
        0.into()
    } else {
        eprintln!("FAIL: {bad_fetch} fetched and {bad_copy} copied texels wrong");
        1.into()
    }
}
