//! Phase 3C General Compute end-to-end validation through `atrium-vk-icd` C ABI
//! against a live `Tier2Backend` + `Tier2Registry` + `atrium-spv-compile` daemon.
//!
//! Exercises:
//! - Multi-workgroup indexing (`GlobalInvocationId`, `LocalInvocationId`, `WorkgroupId`)
//! - Structured branching/loops
//! - `Workgroup` shared memory + `OpControlBarrier`
//! - Storage & workgroup atomics (`AtomicAdd`, `AtomicMin`, `AtomicMax`,
//!   `AtomicExchange`, `AtomicCompareExchange`)
//! - `VkPhysicalDeviceSubgroupProperties` + `GroupNonUniform` subgroup ops
//! - Three Phase 3C workloads (`vadd`, `reduce`, tiled `matmul`) across multiple
//!   shapes including partial/tail last workgroups, verifying EVERY output
//!   element and untouched pre/post guard elements via Vulkan `VkBuffer` /
//!   `VkDescriptorSet` / `vkMapMemory` against deterministic CPU references.

mod common;

use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct_gpu_host::{Backend, Listener, Tier2Backend, Tier2Registry};
use ash::vk::{self, Handle};
use atrium_spv_loader::LoaderConfig;
use atrium_vk_icd::{
    vkAllocateCommandBuffers, vkAllocateDescriptorSets, vkAllocateMemory, vkBeginCommandBuffer,
    vkBindBufferMemory, vkCmdBindDescriptorSets, vkCmdBindPipeline, vkCmdDispatch,
    vkCreateBuffer, vkCreateCommandPool, vkCreateComputePipelines, vkCreateDescriptorPool,
    vkCreateDescriptorSetLayout, vkCreateDevice, vkCreateInstance, vkCreatePipelineLayout,
    vkDestroyBuffer, vkDestroyCommandPool, vkDestroyDescriptorPool, vkDestroyDescriptorSetLayout,
    vkDestroyDevice, vkDestroyInstance, vkDestroyPipeline, vkDestroyPipelineLayout,
    vkDestroyShaderModule, vkEndCommandBuffer, vkEnumeratePhysicalDevices,
    vkFlushMappedMemoryRanges, vkFreeCommandBuffers, vkFreeMemory, vkGetBufferMemoryRequirements,
    vkGetDeviceQueue, vkGetPhysicalDeviceProperties2, vkInvalidateMappedMemoryRanges, vkMapMemory,
    vkQueueSubmit, vkQueueWaitIdle, vkUnmapMemory, vkUpdateDescriptorSets,
};
use fresco_compute::workloads::*;
use tempfile::TempDir;

use common::{
    EnvLock, VkCommandBuffer, VkDevice, VkInstance, VkPhysicalDevice, VkQueue,
    locate_compile_binary, make_shader_module, tmp_socket,
};

struct Phase3cDaemon {
    sock: std::path::PathBuf,
    _cache_dir: TempDir,
    _tier2_backend: Arc<Tier2Backend>,
    _server_thread: thread::JoinHandle<()>,
    _env: EnvLock,
}

impl Phase3cDaemon {
    fn start(name: &str) -> Self {
        Self::start_with_backend(name, None)
    }

    fn start_with_backend(name: &str, force_backend: Option<&str>) -> Self {
        let sock = tmp_socket(name);
        let _ = std::fs::remove_file(&sock);
        let cache_dir = TempDir::new().unwrap();
        let registry = Arc::new(Tier2Registry::new(LoaderConfig {
            cache_root: cache_dir.path().to_path_buf(),
            abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
            compile_binary: locate_compile_binary(),
        }));
        let tier2_backend = Arc::new(Tier2Backend::new(registry.clone()));
        tier2_backend.set_compute_output_capacity(64 * 1024);
        let backend_for_listener: Arc<dyn Backend> = tier2_backend.clone();
        let listener = Listener::bind(&sock, backend_for_listener)
            .unwrap()
            .with_tier2_registry(registry);
        let server_thread = thread::spawn(move || {
            let _ = listener.accept_loop();
        });
        thread::sleep(Duration::from_millis(50));
        let env = match force_backend {
            Some(b) => EnvLock::set_with_force_backend(&sock, b),
            None => EnvLock::set(&sock),
        };
        Self {
            sock,
            _cache_dir: cache_dir,
            _tier2_backend: tier2_backend,
            _server_thread: server_thread,
            _env: env,
        }
    }
}

impl Drop for Phase3cDaemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
    }
}

struct SsboAlloc {
    buf: u64,
    mem: u64,
    size: u64,
}

struct VkCtx {
    instance: VkInstance,
    pd: VkPhysicalDevice,
    device: VkDevice,
    queue: VkQueue,
    cmd_pool: u64,
}

impl VkCtx {
    fn new() -> Self {
        let mut instance: VkInstance = std::ptr::null_mut();
        // SAFETY: null pCreateInfo/pAllocator uses default instance creation.
        unsafe {
            assert_eq!(vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance), 0);
        }
        let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut()];
        let mut cap: u32 = 1;
        // SAFETY: instance is live and pds holds 1 slot.
        unsafe {
            assert_eq!(vkEnumeratePhysicalDevices(instance, &mut cap, pds.as_mut_ptr()), 0);
        }
        assert_eq!(cap, 1);

        let mut device: VkDevice = std::ptr::null_mut();
        // SAFETY: pds[0] is valid.
        unsafe {
            assert_eq!(vkCreateDevice(pds[0], std::ptr::null(), std::ptr::null(), &mut device), 0);
        }
        let mut queue: VkQueue = std::ptr::null_mut();
        // SAFETY: device is valid.
        unsafe { vkGetDeviceQueue(device, 0, 0, &mut queue); }

        let mut cmd_pool: u64 = 0;
        // SAFETY: device is valid; default pool creation.
        unsafe {
            assert_eq!(vkCreateCommandPool(device, std::ptr::null(), std::ptr::null(), &mut cmd_pool), 0);
        }
        Self { instance, pd: pds[0], device, queue, cmd_pool }
    }

    fn alloc_ssbo(&self, initial: &[u8]) -> SsboAlloc {
        let size = initial.len().max(16) as u64;
        let bci = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut buf: u64 = 0;
        // SAFETY: bci and device are valid.
        unsafe {
            assert_eq!(
                vkCreateBuffer(self.device, (&bci as *const vk::BufferCreateInfo).cast(), std::ptr::null(), &mut buf),
                0
            );
        }
        let mut req = vk::MemoryRequirements::default();
        // SAFETY: buf and device are valid.
        unsafe { vkGetBufferMemoryRequirements(self.device, buf, &mut req); }
        let alloc_size = req.size.max(size);
        let mai = vk::MemoryAllocateInfo::default().allocation_size(alloc_size);
        let mut mem: u64 = 0;
        // SAFETY: mai and device are valid.
        unsafe {
            assert_eq!(
                vkAllocateMemory(self.device, (&mai as *const vk::MemoryAllocateInfo).cast(), std::ptr::null(), &mut mem),
                0
            );
            assert_eq!(vkBindBufferMemory(self.device, buf, mem, 0), 0);
        }
        let ssbo = SsboAlloc { buf, mem, size };
        self.write_ssbo(&ssbo, initial);
        ssbo
    }

    fn write_ssbo(&self, ssbo: &SsboAlloc, bytes: &[u8]) {
        assert!(bytes.len() as u64 <= ssbo.size);
        let mut ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: mapping whole buffer memory.
        unsafe {
            assert_eq!(vkMapMemory(self.device, ssbo.mem, 0, vk::WHOLE_SIZE, 0, &mut ptr), 0);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let range = vk::MappedMemoryRange::default()
                .memory(vk::DeviceMemory::from_raw(ssbo.mem))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            assert_eq!(
                vkFlushMappedMemoryRanges(self.device, 1, (&range as *const vk::MappedMemoryRange).cast()),
                0
            );
            vkUnmapMemory(self.device, ssbo.mem);
        }
    }

    fn read_ssbo(&self, ssbo: &SsboAlloc, len: usize) -> Vec<u8> {
        assert!(len as u64 <= ssbo.size);
        let mut out = vec![0u8; len];
        let mut ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: invalidating and mapping whole buffer memory for host readback.
        unsafe {
            assert_eq!(vkMapMemory(self.device, ssbo.mem, 0, vk::WHOLE_SIZE, 0, &mut ptr), 0);
            let range = vk::MappedMemoryRange::default()
                .memory(vk::DeviceMemory::from_raw(ssbo.mem))
                .offset(0)
                .size(vk::WHOLE_SIZE);
            assert_eq!(
                vkInvalidateMappedMemoryRanges(self.device, 1, (&range as *const vk::MappedMemoryRange).cast()),
                0
            );
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), len);
            vkUnmapMemory(self.device, ssbo.mem);
        }
        out
    }

    fn destroy_ssbo(&self, ssbo: SsboAlloc) {
        // SAFETY: ssbo handles belong to self.device and are no longer in use.
        unsafe {
            vkDestroyBuffer(self.device, ssbo.buf, std::ptr::null());
            vkFreeMemory(self.device, ssbo.mem, std::ptr::null());
        }
    }

    fn create_compute_pipeline(&self, spv: &[u8], binding_count: u32) -> (u64, u64, u64, u64) {
        let cs_mod = make_shader_module(self.device, spv);
        let bindings: Vec<vk::DescriptorSetLayoutBinding<'static>> = (0..binding_count)
            .map(|b| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(b)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        let mut set_layout: u64 = 0;
        // SAFETY: dsl_ci is valid.
        unsafe {
            assert_eq!(
                vkCreateDescriptorSetLayout(
                    self.device,
                    (&dsl_ci as *const vk::DescriptorSetLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut set_layout,
                ),
                0
            );
        }
        let dsl_handles = [vk::DescriptorSetLayout::from_raw(set_layout)];
        let pl_ci = vk::PipelineLayoutCreateInfo::default().set_layouts(&dsl_handles);
        let mut pipe_layout: u64 = 0;
        // SAFETY: pl_ci is valid.
        unsafe {
            assert_eq!(
                vkCreatePipelineLayout(
                    self.device,
                    (&pl_ci as *const vk::PipelineLayoutCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pipe_layout,
                ),
                0
            );
        }

        let stage = vk::PipelineShaderStageCreateInfo {
            s_type: vk::StructureType::PIPELINE_SHADER_STAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: vk::PipelineShaderStageCreateFlags::empty(),
            stage: vk::ShaderStageFlags::COMPUTE,
            module: vk::ShaderModule::from_raw(cs_mod),
            p_name: b"main\0".as_ptr().cast::<c_char>(),
            p_specialization_info: std::ptr::null(),
            _marker: std::marker::PhantomData,
        };
        let cp_ci = vk::ComputePipelineCreateInfo {
            s_type: vk::StructureType::COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: vk::PipelineCreateFlags::empty(),
            stage,
            layout: vk::PipelineLayout::from_raw(pipe_layout),
            base_pipeline_handle: vk::Pipeline::null(),
            base_pipeline_index: 0,
            _marker: std::marker::PhantomData,
        };
        let mut pipeline: u64 = 0;
        // SAFETY: cp_ci is valid.
        unsafe {
            assert_eq!(
                vkCreateComputePipelines(
                    self.device,
                    0,
                    1,
                    (&cp_ci as *const vk::ComputePipelineCreateInfo).cast(),
                    std::ptr::null(),
                    &mut pipeline,
                ),
                0
            );
        }
        assert_ne!(pipeline, 0);
        (cs_mod, set_layout, pipe_layout, pipeline)
    }

    fn dispatch_ssbos(
        &self,
        pipeline: u64,
        set_layout: u64,
        pipe_layout: u64,
        ssbos: &[&SsboAlloc],
        groups: [u32; 3],
    ) {
        let pool_sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: ssbos.len().max(1) as u32,
        }];
        let dp_ci = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        let mut dpool: u64 = 0;
        // SAFETY: dp_ci is valid.
        unsafe {
            assert_eq!(
                vkCreateDescriptorPool(
                    self.device,
                    (&dp_ci as *const vk::DescriptorPoolCreateInfo).cast(),
                    std::ptr::null(),
                    &mut dpool,
                ),
                0
            );
        }
        let layouts = [vk::DescriptorSetLayout::from_raw(set_layout)];
        let dsa = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(vk::DescriptorPool::from_raw(dpool))
            .set_layouts(&layouts);
        let mut set: u64 = 0;
        // SAFETY: dsa is valid.
        unsafe {
            assert_eq!(
                vkAllocateDescriptorSets(
                    self.device,
                    (&dsa as *const vk::DescriptorSetAllocateInfo).cast(),
                    &mut set,
                ),
                0
            );
        }
        let buf_infos: Vec<vk::DescriptorBufferInfo> = ssbos
            .iter()
            .map(|s| {
                vk::DescriptorBufferInfo::default()
                    .buffer(vk::Buffer::from_raw(s.buf))
                    .offset(0)
                    .range(vk::WHOLE_SIZE)
            })
            .collect();
        let writes: Vec<vk::WriteDescriptorSet<'_>> = (0..ssbos.len())
            .map(|b| {
                vk::WriteDescriptorSet::default()
                    .dst_set(vk::DescriptorSet::from_raw(set))
                    .dst_binding(b as u32)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(std::slice::from_ref(&buf_infos[b]))
            })
            .collect();
        // SAFETY: writes references live buf_infos for this call.
        unsafe {
            vkUpdateDescriptorSets(self.device, writes.len() as u32, writes.as_ptr().cast(), 0, std::ptr::null());
        }

        let cb_ai = vk::CommandBufferAllocateInfo::default()
            .command_pool(vk::CommandPool::from_raw(self.cmd_pool))
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let mut cb: VkCommandBuffer = std::ptr::null_mut();
        // SAFETY: cb_ai is valid.
        unsafe {
            assert_eq!(
                vkAllocateCommandBuffers(self.device, (&cb_ai as *const vk::CommandBufferAllocateInfo).cast(), &mut cb),
                0
            );
            assert_eq!(vkBeginCommandBuffer(cb, std::ptr::null()), 0);
            vkCmdBindPipeline(cb, vk::PipelineBindPoint::COMPUTE.as_raw() as u32, pipeline);
            vkCmdBindDescriptorSets(
                cb,
                vk::PipelineBindPoint::COMPUTE.as_raw() as u32,
                pipe_layout,
                0,
                1,
                &set,
                0,
                std::ptr::null(),
            );
            vkCmdDispatch(cb, groups[0], groups[1], groups[2]);
            assert_eq!(vkEndCommandBuffer(cb), 0);
        }

        let mut submit = [0u8; 72];
        submit[0..4].copy_from_slice(&4u32.to_le_bytes()); // VK_STRUCTURE_TYPE_SUBMIT_INFO
        submit[40..44].copy_from_slice(&1u32.to_le_bytes()); // commandBufferCount
        let cbs = [cb];
        submit[48..56].copy_from_slice(&(cbs.as_ptr() as u64).to_le_bytes());
        // SAFETY: submit holds valid primary command buffer handle.
        unsafe {
            assert_eq!(vkQueueSubmit(self.queue, 1, submit.as_ptr().cast(), std::ptr::null_mut()), 0);
            assert_eq!(vkQueueWaitIdle(self.queue), 0);
            vkFreeCommandBuffers(self.device, self.cmd_pool, 1, cbs.as_ptr());
            vkDestroyDescriptorPool(self.device, dpool, std::ptr::null());
        }
    }

    fn destroy_pipeline_bundle(&self, cs_mod: u64, set_layout: u64, pipe_layout: u64, pipeline: u64) {
        // SAFETY: all handles belong to self.device.
        unsafe {
            vkDestroyPipeline(self.device, pipeline, std::ptr::null());
            vkDestroyPipelineLayout(self.device, pipe_layout, std::ptr::null());
            vkDestroyDescriptorSetLayout(self.device, set_layout, std::ptr::null());
            vkDestroyShaderModule(self.device, cs_mod, std::ptr::null());
        }
    }
}

impl Drop for VkCtx {
    fn drop(&mut self) {
        // SAFETY: reverse-order teardown of Vulkan handles created by VkCtx.
        unsafe {
            vkDestroyCommandPool(self.device, self.cmd_pool, std::ptr::null());
            vkDestroyDevice(self.device, std::ptr::null());
            vkDestroyInstance(self.instance, std::ptr::null());
        }
    }
}

#[test]
fn vk_phase3c_vadd_multi_shape_with_partial_tail_and_guards() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _daemon = Phase3cDaemon::start("p3c_vadd");
    let ctx = VkCtx::new();
    let local_x = 16u32;
    let spv = build_vadd_spv(local_x);
    let (cs_mod, set_layout, pipe_layout, pipeline) = ctx.create_compute_pipeline(&spv, 4);

    for (idx, &len) in [1usize, 15, 16, 17, 65, 257].iter().enumerate() {
        let (a, b) = make_vadd_inputs(len, 1000 + idx as u32);
        let expected = cpu_vadd_u32(&a, &b);

        let params: Vec<u8> = [len as u32, GUARD_WORDS as u32]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let ssbo_p = ctx.alloc_ssbo(&params);
        let ssbo_a = ctx.alloc_ssbo(&pack_guarded_words(&a, GUARD_WORDS));
        let ssbo_b = ctx.alloc_ssbo(&pack_guarded_words(&b, GUARD_WORDS));
        let out_init = pack_guarded_words(&vec![0xDEAD_BEEFu32; len], GUARD_WORDS);
        let ssbo_o = ctx.alloc_ssbo(&out_init);

        let gx = (len as u32).div_ceil(local_x);
        ctx.dispatch_ssbos(pipeline, set_layout, pipe_layout, &[&ssbo_p, &ssbo_a, &ssbo_b, &ssbo_o], [gx, 1, 1]);

        let got = ctx.read_ssbo(&ssbo_o, out_init.len());
        verify_guarded_u32(&got, &expected, GUARD_WORDS, &format!("vk vadd len={len}"));

        ctx.destroy_ssbo(ssbo_p);
        ctx.destroy_ssbo(ssbo_a);
        ctx.destroy_ssbo(ssbo_b);
        ctx.destroy_ssbo(ssbo_o);
    }

    ctx.destroy_pipeline_bundle(cs_mod, set_layout, pipe_layout, pipeline);
}

#[test]
fn vk_phase3c_reduce_shared_memory_barriers_atomics_and_tail_workgroups() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _daemon = Phase3cDaemon::start("p3c_reduce");
    let ctx = VkCtx::new();
    let local_x = 16u32;
    let spv = build_reduce_spv(local_x);
    let (cs_mod, set_layout, pipe_layout, pipeline) = ctx.create_compute_pipeline(&spv, 3);

    for (idx, &len) in [1usize, 7, 15, 16, 17, 65, 129].iter().enumerate() {
        let vals = make_reduce_inputs(len, 2000 + idx as u32);
        let expected = cpu_reduce(&vals);

        let params: Vec<u8> = [len as u32, GUARD_WORDS as u32]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let in_words: Vec<u32> = vals.iter().map(|&v| v as u32).collect();
        let out_init = pack_guarded_words(&[0u32, i32::MAX as u32, i32::MIN as u32], GUARD_WORDS);

        let ssbo_p = ctx.alloc_ssbo(&params);
        let ssbo_i = ctx.alloc_ssbo(&pack_guarded_words(&in_words, GUARD_WORDS));
        let ssbo_o = ctx.alloc_ssbo(&out_init);

        let gx = (len as u32).div_ceil(local_x);
        ctx.dispatch_ssbos(pipeline, set_layout, pipe_layout, &[&ssbo_p, &ssbo_i, &ssbo_o], [gx, 1, 1]);

        let got = ctx.read_ssbo(&ssbo_o, out_init.len());
        verify_guarded_i32(
            &got,
            &[expected.sum, expected.min, expected.max],
            GUARD_WORDS,
            &format!("vk reduce len={len}"),
        );

        ctx.destroy_ssbo(ssbo_p);
        ctx.destroy_ssbo(ssbo_i);
        ctx.destroy_ssbo(ssbo_o);
    }

    ctx.destroy_pipeline_bundle(cs_mod, set_layout, pipe_layout, pipeline);
}

#[test]
fn vk_phase3c_matmul_tiled_shared_memory_partial_tiles_and_guards() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _daemon = Phase3cDaemon::start("p3c_matmul");
    let ctx = VkCtx::new();
    let tile = 4u32;
    let spv = build_matmul_tiled_spv(tile);
    let (cs_mod, set_layout, pipe_layout, pipeline) = ctx.create_compute_pipeline(&spv, 4);

    for (idx, &(m, n, k)) in [
        (1u32, 1u32, 1u32),
        (3, 5, 2),
        (4, 4, 4),
        (5, 7, 6),
        (11, 9, 13),
    ]
    .iter()
    .enumerate()
    {
        let (a, b) = make_matmul_inputs(m, n, k, 3000 + idx as u32);
        let expected = cpu_matmul_f32(&a, &b, m, n, k);

        let params: Vec<u8> = [m, n, k, GUARD_WORDS as u32]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect();
        let out_init = pack_guarded_f32(&vec![-999.0f32; (m * n) as usize], GUARD_WORDS);

        let ssbo_p = ctx.alloc_ssbo(&params);
        let ssbo_a = ctx.alloc_ssbo(&pack_guarded_f32(&a, GUARD_WORDS));
        let ssbo_b = ctx.alloc_ssbo(&pack_guarded_f32(&b, GUARD_WORDS));
        let ssbo_c = ctx.alloc_ssbo(&out_init);

        let gx = n.div_ceil(tile);
        let gy = m.div_ceil(tile);
        ctx.dispatch_ssbos(pipeline, set_layout, pipe_layout, &[&ssbo_p, &ssbo_a, &ssbo_b, &ssbo_c], [gx, gy, 1]);

        let got = ctx.read_ssbo(&ssbo_c, out_init.len());
        verify_guarded_f32(&got, &expected, 0.0, GUARD_WORDS, &format!("vk matmul {m}x{n}x{k}"));

        ctx.destroy_ssbo(ssbo_p);
        ctx.destroy_ssbo(ssbo_a);
        ctx.destroy_ssbo(ssbo_b);
        ctx.destroy_ssbo(ssbo_c);
    }

    ctx.destroy_pipeline_bundle(cs_mod, set_layout, pipe_layout, pipeline);
}

#[test]
fn vk_phase3c_atomics_cas_workgroup_and_subgroups_end_to_end() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _daemon = Phase3cDaemon::start("p3c_atom_sg");
    let ctx = VkCtx::new();

    // 1. Check subgroup properties advertised via Vulkan 1.1/Properties2.
    let mut sg_props = vk::PhysicalDeviceSubgroupProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut sg_props);
    // SAFETY: ctx.pd and props2 are live.
    unsafe {
        vkGetPhysicalDeviceProperties2(ctx.pd, (&mut props2 as *mut vk::PhysicalDeviceProperties2).cast());
    }
    assert!(sg_props.supported_operations.contains(
        vk::SubgroupFeatureFlags::BASIC
            | vk::SubgroupFeatureFlags::VOTE
            | vk::SubgroupFeatureFlags::ARITHMETIC
            | vk::SubgroupFeatureFlags::BALLOT
            | vk::SubgroupFeatureFlags::SHUFFLE
            | vk::SubgroupFeatureFlags::SHUFFLE_RELATIVE,
    ));

    // 2. Dispatch storage & workgroup atomics + CAS kernel (3 workgroups x 8 invocations).
    let atom_spv = build_atomics_cas_spv(8);
    let (a_mod, a_dsl, a_pl, a_pipe) = ctx.create_compute_pipeline(&atom_spv, 1);
    let mut init = vec![0i32; 16];
    init[1] = 1000;
    init[2] = -1000;
    init[3] = 42;
    init[4] = 10;
    let init_bytes: Vec<u8> = init.iter().flat_map(|v| v.to_le_bytes()).collect();
    let ssbo_atom = ctx.alloc_ssbo(&init_bytes);
    ctx.dispatch_ssbos(a_pipe, a_dsl, a_pl, &[&ssbo_atom], [3, 1, 1]);
    let atom_out = bytes_to_words(&ctx.read_ssbo(&ssbo_atom, init_bytes.len()));
    assert_eq!(atom_out[0] as i32, 24);
    assert_eq!(atom_out[1] as i32, -33);
    assert_eq!(atom_out[2] as i32, 123);
    assert_eq!(atom_out[3] as i32, 555);
    assert_eq!(atom_out[4] as i32, 200);
    assert_eq!(atom_out[5] as i32, 225);
    assert_eq!(atom_out[6] as i32, 42);
    assert_eq!(atom_out[7] as i32, 1);
    assert_eq!(atom_out[8] as i32, 100);
    ctx.destroy_ssbo(ssbo_atom);
    ctx.destroy_pipeline_bundle(a_mod, a_dsl, a_pl, a_pipe);

    // 3. Dispatch GroupNonUniform subgroup ops kernel through Tier-2 Vulkan pipeline.
    let sg_spv = build_subgroup_ops_spv(4);
    let (s_mod, s_dsl, s_pl, s_pipe) = ctx.create_compute_pipeline(&sg_spv, 1);
    let sg_init = vec![0u8; 4 * 8 * 4];
    let ssbo_sg = ctx.alloc_ssbo(&sg_init);
    ctx.dispatch_ssbos(s_pipe, s_dsl, s_pl, &[&ssbo_sg], [1, 1, 1]);
    let sg_out = bytes_to_words(&ctx.read_ssbo(&ssbo_sg, sg_init.len()));
    // Under Tier-2 (subgroup_size == 1), every lane is subgroup_local_id 0 with ballot=1, val=1.
    assert_eq!(sg_props.subgroup_size, 1);
    for lane in 0..4usize {
        let base = lane * 8;
        assert_eq!(sg_out[base + 0], 1, "Elect lane {lane}");
        assert_eq!(sg_out[base + 1], 1, "All lane {lane}");
        assert_eq!(sg_out[base + 2], 1, "Any lane {lane}");
        assert_eq!(sg_out[base + 3], 1, "AllEqual lane {lane}");
        assert_eq!(sg_out[base + 4], 1, "Ballot lane {lane}");
        assert_eq!(sg_out[base + 5], 1, "BroadcastFirst lane {lane}");
        assert_eq!(sg_out[base + 6], 1, "Reduce IAdd lane {lane}");
        assert_eq!(sg_out[base + 7], 1, "ShuffleXor lane {lane}");
    }
    ctx.destroy_ssbo(ssbo_sg);
    ctx.destroy_pipeline_bundle(s_mod, s_dsl, s_pl, s_pipe);
}

#[test]
fn vk_phase3c_num_workgroups_cranelift_and_bespoke() {
    let _ = env_logger::builder().is_test(true).try_init();
    let ls = [2u32, 2, 1];
    let spv_3d = build_num_workgroups_3d_spv(ls);
    let spv_1d = build_num_workgroups_spv(4);

    for backend in ["cranelift", "bespoke"] {
        let _daemon = Phase3cDaemon::start_with_backend(&format!("p3c_nwg_{backend}"), Some(backend));
        let ctx = VkCtx::new();

        // 1. 3D multi-workgroup dispatch [3, 2, 4] with local_size = [2, 2, 1].
        let grid = [3u32, 2, 4];
        let total_inv = (grid[0] * ls[0] * grid[1] * ls[1] * grid[2] * ls[2]) as usize;
        let sentinel = 0xCAFE_F00Du32;
        let init_words = vec![sentinel; total_inv * 6 + GUARD_WORDS];
        let init_bytes: Vec<u8> = init_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let (m3, d3, p3, pipe3) = ctx.create_compute_pipeline(&spv_3d, 1);
        let ssbo3 = ctx.alloc_ssbo(&init_bytes);
        ctx.dispatch_ssbos(pipe3, d3, p3, &[&ssbo3], grid);
        let out3 = bytes_to_words(&ctx.read_ssbo(&ssbo3, init_bytes.len()));
        for gz in 0..(grid[2] * ls[2]) {
            for gy in 0..(grid[1] * ls[1]) {
                for gx in 0..(grid[0] * ls[0]) {
                    let lin = ((gz * (grid[1] * ls[1]) + gy) * (grid[0] * ls[0]) + gx) as usize;
                    let base = lin * 6;
                    assert_eq!(
                        &out3[base..base + 3],
                        &grid,
                        "{backend}: NumWorkgroups mismatch at ({gx},{gy},{gz})"
                    );
                    assert_eq!(out3[base + 3], gx / ls[0], "{backend}: wg.x");
                    assert_eq!(out3[base + 4], gy / ls[1], "{backend}: wg.y");
                    assert_eq!(out3[base + 5], gz / ls[2], "{backend}: wg.z");
                }
            }
        }
        assert!(
            out3[total_inv * 6..].iter().all(|&w| w == sentinel),
            "{backend}: trailing guard sentinel overwritten"
        );
        ctx.destroy_ssbo(ssbo3);
        ctx.destroy_pipeline_bundle(m3, d3, p3, pipe3);

        // 2. 1D workload builder dispatch [5, 1, 1] with local_size = 4.
        let grid_1d = [5u32, 1, 1];
        let inv_1d = 20usize;
        let init1_words = vec![sentinel; inv_1d * 5 + GUARD_WORDS];
        let init1_bytes: Vec<u8> = init1_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let (m1, d1, p1, pipe1) = ctx.create_compute_pipeline(&spv_1d, 1);
        let ssbo1 = ctx.alloc_ssbo(&init1_bytes);
        ctx.dispatch_ssbos(pipe1, d1, p1, &[&ssbo1], grid_1d);
        let out1 = bytes_to_words(&ctx.read_ssbo(&ssbo1, init1_bytes.len()));
        for gx in 0..inv_1d {
            let base = gx * 5;
            assert_eq!(&out1[base..base + 3], &grid_1d, "{backend}: 1d nwg at {gx}");
            assert_eq!(out1[base + 3], (gx / 4) as u32, "{backend}: 1d wg.x at {gx}");
            assert_eq!(out1[base + 4], 0, "{backend}: 1d wg.y at {gx}");
        }
        assert!(
            out1[inv_1d * 5..].iter().all(|&w| w == sentinel),
            "{backend}: 1d trailing guard sentinel overwritten"
        );
        ctx.destroy_ssbo(ssbo1);
        ctx.destroy_pipeline_bundle(m1, d1, p1, pipe1);
    }
}
