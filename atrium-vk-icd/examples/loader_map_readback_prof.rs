//! Times today's host-visible path at 8 MiB, both ways, so the cost of the
//! copy path is measured rather than guessed: the GPU fills a HOST_VISIBLE |
//! HOST_COHERENT buffer (vkCmdFillBuffer), then vkMapMemory pulls its bytes
//! (timed, every word checked); the CPU writes the whole mapping and
//! vkUnmapMemory pushes it (timed), and a copy to a second buffer proves the
//! bytes landed. ROUNDS (5) rounds each.
//!
//! Run with ATRIUM_VK_PULL_PROF=1 to split the pull: the executor prints
//! `host-read-prof` (its copy out of the BO) and the driver `pull-prof`
//! (`buf-read` is the round trip, host copy and socket included; `store` is
//! the copy into the mapping, `digest` the hash of it).
//!
//! Exit 0 when every word is right, 1 when one is not.
use ash::vk;

const BYTES: u64 = 8 << 20;
const ROUNDS: u32 = 5;

fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(want))
        .expect("memory type")
}

fn median(v: &mut [u128]) -> u128 {
    v.sort_unstable();
    v[v.len() / 2]
}

fn main() -> std::process::ExitCode {
    // SAFETY: one device, used from this thread; the queue is idle before
    // every map, and nothing reads a mapping after its unmap.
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
        let buffer = || {
            let b = dev
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(BYTES)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST),
                    None,
                )
                .expect("buffer");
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
                .expect("memory");
            dev.bind_buffer_memory(b, m, 0).expect("bind");
            (b, m)
        };
        let (a, amem) = buffer();
        let (b, bmem) = buffer();
        let words = (BYTES / 4) as usize;
        let run = |rec: &dyn Fn()| {
            dev.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).expect("begin");
            rec();
            let host = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            dev.cmd_pipeline_barrier(cb, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &host, &[], &[]);
            dev.end_command_buffer(cb).expect("end");
            dev.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null()).expect("submit");
            dev.queue_wait_idle(queue).expect("wait");
        };
        let (mut pull, mut push) = (Vec::new(), Vec::new());
        let mut wrong = 0u32;
        for r in 0..ROUNDS {
            // GPU writes, the map pulls.
            let fill = 0x5a00_0000 | r;
            run(&|| dev.cmd_fill_buffer(cb, a, 0, BYTES, fill));
            let t = std::time::Instant::now();
            let p = dev.map_memory(amem, 0, BYTES, vk::MemoryMapFlags::empty()).expect("map").cast::<u32>();
            pull.push(t.elapsed().as_micros());
            let bad = (0..words).filter(|&i| p.add(i).read_volatile() != fill).count();
            if bad != 0 {
                println!("round {r} pull: {bad} words wrong");
                wrong += 1;
            }
            // The CPU writes, the unmap pushes.
            let mark = 0xc300_0000 | r;
            for i in 0..words {
                p.add(i).write_volatile(mark ^ i as u32);
            }
            let t = std::time::Instant::now();
            dev.unmap_memory(amem);
            push.push(t.elapsed().as_micros());
            run(&|| dev.cmd_copy_buffer(cb, a, b, &[vk::BufferCopy { src_offset: 0, dst_offset: 0, size: BYTES }]));
            let q = dev.map_memory(bmem, 0, BYTES, vk::MemoryMapFlags::empty()).expect("map b").cast::<u32>();
            let bad = (0..words).filter(|&i| q.add(i).read_volatile() != mark ^ i as u32).count();
            dev.unmap_memory(bmem);
            if bad != 0 {
                println!("round {r} push: {bad} words wrong");
                wrong += 1;
            }
            println!("round {r}: map (pull) {} us, unmap (push) {} us", pull[r as usize], push[r as usize]);
        }
        let (pmin, pmax) = (*pull.iter().min().unwrap(), *pull.iter().max().unwrap());
        let (umin, umax) = (*push.iter().min().unwrap(), *push.iter().max().unwrap());
        println!(
            "8 MiB map (pull): median {} us, {pmin}..{pmax}; unmap (push): median {} us, {umin}..{umax}",
            median(&mut pull),
            median(&mut push)
        );
        dev.device_wait_idle().ok();
        for (buf, mem) in [(a, amem), (b, bmem)] {
            dev.destroy_buffer(buf, None);
            dev.free_memory(mem, None);
        }
        dev.destroy_command_pool(pool, None);
        dev.destroy_device(None);
        instance.destroy_instance(None);
        if wrong == 0 {
            println!("PASS: {ROUNDS} rounds of 8 MiB both ways");
            std::process::ExitCode::SUCCESS
        } else {
            println!("FAIL: {wrong} rounds with wrong words");
            std::process::ExitCode::FAILURE
        }
    }
}
