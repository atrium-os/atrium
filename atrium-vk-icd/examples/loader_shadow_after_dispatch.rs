//! `examples/loader_shadow_after_dispatch`: the executor keeps a CPU copy of
//! what the host last wrote to a buffer (its shadow) and may serve
//! `vkCmdCopyBuffer` sources and its own CPU reads from it. Any GPU write must
//! drop it first. Three submits on one host-visible buffer:
//!
//! 1. host writes 9, then a copy to B: B is 9 (the shadow may serve it);
//! 2. a dispatch adds 1, then a copy to B: B is 10, not the shadow's 9;
//! 3. host writes 20, a dispatch adds 1, a copy to B: B is 21.
//!
//! Passes when every copy holds the value the GPU last wrote.

use ash::vk;
use rspirv::binary::Assemble;
use rspirv::spirv::{AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl, MemoryModel, StorageClass};

/// `buffer B { uint d[]; }; void main() { d[0] += 1; }`
fn build_add_one_cs() -> Vec<u32> {
    use rspirv::dr::Operand::LiteralBit32 as L;
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u = b.type_int(32, 0);
    let fnty = b.type_function(void, vec![]);
    let arr = b.type_runtime_array(u);
    b.decorate(arr, Decoration::ArrayStride, vec![L(4)]);
    let sb = b.type_struct(vec![arr]);
    b.decorate(sb, Decoration::Block, vec![]);
    b.member_decorate(sb, 0, Decoration::Offset, vec![L(0)]);
    let p_sb = b.type_pointer(None, StorageClass::StorageBuffer, sb);
    let p_su = b.type_pointer(None, StorageClass::StorageBuffer, u);
    let ssbo = b.variable(p_sb, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![L(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![L(0)]);
    let zero = b.constant_bit32(u, 0);
    let one = b.constant_bit32(u, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, fnty).unwrap();
    b.begin_block(None).unwrap();
    let dp = b.access_chain(p_su, None, ssbo, vec![zero, zero]).unwrap();
    let d = b.load(u, None, dp, None, vec![]).unwrap();
    let sum = b.i_add(u, None, d, one).unwrap();
    b.store(dp, sum, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
    b.module().assemble()
}

unsafe fn find_memory_type(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    type_filter: u32,
    want: vk::MemoryPropertyFlags,
) -> u32 {
    let mp = instance.get_physical_device_memory_properties(physical);
    for i in 0..mp.memory_type_count {
        if (type_filter & (1u32 << i)) != 0
            && mp.memory_types[i as usize].property_flags.contains(want)
        { return i; }
    }
    panic!("no compatible memory type for filter={type_filter:#b} props={want:?}");
}

struct HostBuf {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    map: *mut u8,
}

unsafe fn host_buf(instance: &ash::Instance, pd: vk::PhysicalDevice, device: &ash::Device, size: u64, usage: vk::BufferUsageFlags) -> HostBuf {
    let buf = device
        .create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE), None)
        .expect("buffer");
    let req = device.get_buffer_memory_requirements(buf);
    let mt = find_memory_type(instance, pd, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT);
    let mem = device
        .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None)
        .expect("memory");
    device.bind_buffer_memory(buf, mem, 0).expect("bind");
    let map = device.map_memory(mem, 0, req.size, vk::MemoryMapFlags::empty()).expect("map") as *mut u8;
    HostBuf { buf, mem, map }
}

fn main() -> std::process::ExitCode {
    // SAFETY: one device, used from this thread; every object is created
    // before it is recorded and the queue is idle before a mapping is read.
    unsafe {
        let entry = ash::Entry::load().expect("entry");
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let exts = [vk::KHR_PORTABILITY_ENUMERATION_NAME.as_ptr()];
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app_info)
                    .flags(vk::InstanceCreateFlags::ENUMERATE_PORTABILITY_KHR)
                    .enabled_extension_names(&exts),
                None,
            )
            .expect("instance");
        let pd = instance.enumerate_physical_devices().expect("pds")[0];
        let queue_infos = [vk::DeviceQueueCreateInfo::default().queue_family_index(0).queue_priorities(&[1.0])];
        let device = instance
            .create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&queue_infos), None)
            .expect("device");
        let queue = device.get_device_queue(0, 0);
        let code = build_add_one_cs();
        let cs = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None).expect("cs");
        let a = host_buf(&instance, pd, &device, 16, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC);
        let b = host_buf(&instance, pd, &device, 16, vk::BufferUsageFlags::TRANSFER_DST);
        let dslb = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let dsl = device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&dslb), None).expect("dsl");
        let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 }];
        let pool = device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None).expect("pool");
        let set = device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&[dsl])).expect("set")[0];
        let bi = [vk::DescriptorBufferInfo { buffer: a.buf, offset: 0, range: 16 }];
        device.update_descriptor_sets(&[vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&bi)], &[]);
        let pl = device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None).expect("layout");
        let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(cs).name(c"main");
        let pipe = device
            .create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(pl)], None)
            .map_err(|(_, e)| e)
            .expect("pipeline")[0];
        let cp = device
            .create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(0).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER), None)
            .expect("command pool");
        let cb = device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cp).command_buffer_count(1)).expect("cb")[0];
        // (host value written first, or None; dispatch first?; value B must hold)
        let cases: [(Option<u32>, bool, u32, &str); 3] = [
            (Some(9), false, 9, "host write, copy"),
            (None, true, 10, "dispatch, copy"),
            (Some(20), true, 21, "host write, dispatch, copy"),
        ];
        let mut bad = 0;
        for (host, dispatch, want, what) in cases {
            if let Some(v) = host {
                (a.map as *mut u32).write_unaligned(v);
            }
            (b.map as *mut u32).write_unaligned(0xDEAD_BEEF);
            device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            if dispatch {
                device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
                device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[set], &[]);
                device.cmd_dispatch(cb, 1, 1, 1);
                let mb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::SHADER_WRITE).dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
                device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::COMPUTE_SHADER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &mb, &[], &[]);
            }
            device.cmd_copy_buffer(cb, a.buf, b.buf, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: 16 }]);
            let host_b = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE | vk::AccessFlags::SHADER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            device.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::COMPUTE_SHADER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host_b, &[], &[]);
            device.end_command_buffer(cb).expect("end");
            device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
            device.queue_wait_idle(queue).expect("wait");
            let got = (b.map as *const u32).read_unaligned();
            let ok = got == want;
            println!("{what}: B {got} (want {want}){}", if ok { "" } else { "  WRONG" });
            bad += usize::from(!ok);
        }
        device.device_wait_idle().ok();
        device.destroy_command_pool(cp, None);
        for h in [&a, &b] {
            device.unmap_memory(h.mem);
            device.destroy_buffer(h.buf, None);
            device.free_memory(h.mem, None);
        }
        device.destroy_pipeline(pipe, None);
        device.destroy_pipeline_layout(pl, None);
        device.destroy_descriptor_pool(pool, None);
        device.destroy_descriptor_set_layout(dsl, None);
        device.destroy_shader_module(cs, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
        if bad == 0 {
            println!("PASS: every copy holds what the GPU last wrote, after host writes and dispatches");
            std::process::ExitCode::SUCCESS
        } else {
            eprintln!("FAIL: {bad} of 3 copies wrong");
            std::process::ExitCode::FAILURE
        }
    }
}
