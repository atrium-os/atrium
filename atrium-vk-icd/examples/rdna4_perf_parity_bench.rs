//! Paired Vulkan 1.3 performance parity & multi-client isolation benchmark
//! for AMD Radeon AI PRO R9700 (GFX12 / Navi 48).
//!
//! Uses only standard Vulkan 1.3 API calls loaded from `libvulkan.so.1` via
//! `ash`, so the exact same source and SPIR-V binaries run on BOTH:
//!   - Ubuntu Linux Mesa RADV (`x86_64-unknown-linux-gnu`)
//!   - FreeBSD 16 VFIO guest Atrium ICD (`x86_64-unknown-freebsd`)
//!
//! Workloads verified against CPU reference and timed with both GPU hardware
//! timestamps (`VK_QUERY_TYPE_TIMESTAMP`) and host wall clock:
//!   W1: GPU timestamp calibration positive control (K=256 vs K=1024 FMA loops)
//!   W2: Compute FMA throughput (1 MiB `DEVICE_LOCAL` SSBO, 64 iters/elem)
//!   W3: Graphics rasterization (512x512 `DEVICE_LOCAL` RGBA8, 1024 indexed tris)
//!   W4: Hardware Ray Tracing (`VK_KHR_ray_query`, 16-tri grid, 128x128 rays)
//!
//! Modes:
//!   `--run-id <N>`                       Standard parity benchmark run
//!   `--soak-client <ID> --rounds <R>`    Multi-client concurrent isolation soak
//!   `--skip-rt`                          Skip W4 if running without RT

use ash::khr::{acceleration_structure, ray_tracing_pipeline};
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel, FunctionControl, LoopControl,
    MemoryModel, StorageClass,
};
use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::time::Instant;

const COMPUTE_ELEMS: usize = 262_144; // 1 MiB f32
const COMPUTE_WORKGROUP_SIZE: u32 = 64;
const VRAM_BW_ELEMS: usize = 16_777_216; // 64 MiB f32 per buffer (192 MiB/dispatch)
/// W3's square target side and triangle count: 512 and 1024 unless
/// `BENCH_W3_SIZE` / `BENCH_W3_TRIS` say otherwise (for splitting its time
/// into per-pixel and per-triangle work).
fn w3_param(var: &str, default: usize, max: usize) -> usize {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> =
        std::sync::OnceLock::new();
    let m = CACHE.get_or_init(Default::default);
    *m.lock().unwrap().entry(var.to_string()).or_insert_with(|| {
        std::env::var(var).ok().and_then(|v| v.parse().ok()).filter(|&v| v >= 16 && v <= max).unwrap_or(default)
    })
}
#[allow(non_snake_case)]
fn GFX_WIDTH() -> u32 { w3_param("BENCH_W3_SIZE", 512, 4096) as u32 }
#[allow(non_snake_case)]
fn GFX_HEIGHT() -> u32 { GFX_WIDTH() }
#[allow(non_snake_case)]
fn GFX_TRIS() -> usize { w3_param("BENCH_W3_TRIS", 1024, 1 << 20) }
const W7_WIDTH: u32 = 1920;
const W7_HEIGHT: u32 = 1080;
const W7_DRAWS: usize = 64;
const RT_DIM: u32 = 128; // 128 * 128 = 16,384 rays
const RT_HEAVY_DIM: u32 = 512; // 512 * 512 = 262,144 rays

struct Config {
    run_id: u32,
    soak_client: Option<u32>,
    soak_rounds: u32,
    skip_rt: bool,
    broaden: bool,
    broaden_only: bool,
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config {
        run_id: 1,
        soak_client: None,
        soak_rounds: 20,
        skip_rt: false,
        broaden: false,
        broaden_only: false,
    };
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--run-id" => {
                i += 1;
                cfg.run_id = args
                    .get(i)
                    .ok_or("--run-id requires a value")?
                    .parse()
                    .map_err(|e| format!("invalid --run-id: {e}"))?;
            }
            "--soak-client" => {
                i += 1;
                cfg.soak_client = Some(
                    args.get(i)
                        .ok_or("--soak-client requires a value")?
                        .parse()
                        .map_err(|e| format!("invalid --soak-client: {e}"))?,
                );
            }
            "--rounds" => {
                i += 1;
                cfg.soak_rounds = args
                    .get(i)
                    .ok_or("--rounds requires a value")?
                    .parse()
                    .map_err(|e| format!("invalid --rounds: {e}"))?;
            }
            "--skip-rt" => cfg.skip_rt = true,
            "--broaden" => cfg.broaden = true,
            "--broaden-only" => {
                cfg.broaden = true;
                cfg.broaden_only = true;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(cfg)
}

fn load_vulkan_library() -> Result<libloading::Library, String> {
    if let Ok(p) = std::env::var("VULKAN_LOADER_LIB") {
        let lib = unsafe { libloading::Library::new(&p) }
            .map_err(|e| format!("dlopen VULKAN_LOADER_LIB={p}: {e}"))?;
        return Ok(lib);
    }
    let candidates = [
        "libvulkan.so.1",
        "/usr/lib/x86_64-linux-gnu/libvulkan.so.1",
        "/lib/x86_64-linux-gnu/libvulkan.so.1",
        "/usr/local/lib/libvulkan.so.1",
        "/root/lib/libvulkan.so.1",
    ];
    for c in candidates {
        if let Ok(lib) = unsafe { libloading::Library::new(c) } {
            return Ok(lib);
        }
    }
    // Check exe-relative `libvulkan.so.1`
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p: PathBuf = dir.join("libvulkan.so.1");
            if let Ok(lib) = unsafe { libloading::Library::new(&p) } {
                return Ok(lib);
            }
        }
    }
    Err("could not load libvulkan.so.1 (set VULKAN_LOADER_LIB)".into())
}

fn find_mem_type(
    mp: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
    prefer_without: vk::MemoryPropertyFlags,
) -> Option<u32> {
    // Pass 1: exact match without `prefer_without` flags.
    for i in 0..mp.memory_type_count {
        if (type_bits & (1u32 << i)) == 0 {
            continue;
        }
        let flags = mp.memory_types[i as usize].property_flags;
        if flags.contains(required) && !flags.intersects(prefer_without) {
            return Some(i);
        }
    }
    // Pass 2: any match containing `required`.
    for i in 0..mp.memory_type_count {
        if (type_bits & (1u32 << i)) == 0 {
            continue;
        }
        let flags = mp.memory_types[i as usize].property_flags;
        if flags.contains(required) {
            return Some(i);
        }
    }
    None
}

struct BufAlloc {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    _size: u64,
}

struct VkCtx {
    _lib: libloading::Library,
    _entry: ash::Entry,
    instance: ash::Instance,
    _phys: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    accel_ext: acceleration_structure::Device,
    rt_pipe_ext: Option<ray_tracing_pipeline::Device>,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    timestamp_period_ns: f64,
    has_rt: bool,
    has_dynamic_rendering: bool,
    has_synchronization2: bool,
    sbt_handle_size: u32,
    sbt_handle_align: u32,
    sbt_base_align: u32,
    device_local_idx: u32,
    host_visible_idx: u32,
    is_discrete_vram_unmappable: bool,
    scratch_align: u64,
}

impl VkCtx {
    fn new(skip_rt: bool) -> Result<Self, String> {
        let lib = load_vulkan_library()?;
        let get_ipa: libloading::Symbol<vk::PFN_vkGetInstanceProcAddr> =
            unsafe { lib.get(b"vkGetInstanceProcAddr\0") }
                .or_else(|_| unsafe { lib.get(b"vk_icdGetInstanceProcAddr\0") })
                .map_err(|e| format!("lookup vkGetInstanceProcAddr: {e}"))?;
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: *get_ipa,
        };
        let entry = unsafe { ash::Entry::from_static_fn(static_fn) };

        let app_name = CString::new("rdna4_perf_parity_bench").unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .api_version(vk::API_VERSION_1_3);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|e| format!("vkCreateInstance: {e:?}"))?;

        let phys_list = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("vkEnumeratePhysicalDevices: {e:?}"))?;
        if phys_list.is_empty() {
            return Err("no Vulkan physical devices found".into());
        }
        // BENCH_DEVICE_ID (e.g. 0x13c0, the Ryzen iGPU) picks that PCI device id,
        // so a host with a discrete card and an iGPU on RADV times the iGPU.
        let want_id = std::env::var("BENCH_DEVICE_ID").ok().map(|v| {
            u32::from_str_radix(v.trim_start_matches("0x"), 16)
                .map_err(|e| format!("BENCH_DEVICE_ID {v:?}: {e}"))
        });
        let want_id = match want_id {
            Some(r) => Some(r?),
            None => None,
        };
        if let Some(id) = want_id {
            if !phys_list.iter().any(|&p| unsafe { instance.get_physical_device_properties(p) }.device_id == id) {
                return Err(format!("BENCH_DEVICE_ID {id:#x}: no such device"));
            }
        }
        // Else prefer a discrete GPU (skip llvmpipe / CPU devices when present).
        let phys = phys_list
            .iter()
            .copied()
            .find(|&p| {
                let props = unsafe { instance.get_physical_device_properties(p) };
                want_id.is_some_and(|id| props.device_id == id)
            })
            .or_else(|| phys_list.iter().copied().find(|&p| {
                let props = unsafe { instance.get_physical_device_properties(p) };
                want_id.is_none() && props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU
            }))
            .or_else(|| {
                phys_list.iter().copied().find(|&p| {
                    let props = unsafe { instance.get_physical_device_properties(p) };
                    props.device_type != vk::PhysicalDeviceType::CPU
                })
            })
            .unwrap_or(phys_list[0]);

        let props = unsafe { instance.get_physical_device_properties(phys) };
        let dev_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy();
        let qf_props = unsafe { instance.get_physical_device_queue_family_properties(phys) };
        let (qfam_idx, qfam) = qf_props
            .iter()
            .enumerate()
            .find(|(_, q)| {
                q.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && q.queue_flags.contains(vk::QueueFlags::COMPUTE)
                    && q.timestamp_valid_bits > 0
            })
            .ok_or("no graphics+compute queue family with valid timestamps")?;
        let mem_props = unsafe { instance.get_physical_device_memory_properties(phys) };

        println!(
            "DEVICE name=\"{}\" vendor=0x{:04x} device=0x{:04x} driverVersion=0x{:08x} timestampPeriodNs={} timestampValidBits={}",
            dev_name,
            props.vendor_id,
            props.device_id,
            props.driver_version,
            props.limits.timestamp_period,
            qfam.timestamp_valid_bits
        );
        if props.limits.timestamp_period <= 0.0 {
            return Err("device reported non-positive timestampPeriod".into());
        }
        println!(
            "MEMORY heaps={} types={}",
            mem_props.memory_heap_count, mem_props.memory_type_count
        );
        for hi in 0..mem_props.memory_heap_count {
            let h = mem_props.memory_heaps[hi as usize];
            println!(
                "  heap[{}]: size_mib={} flags={:?}",
                hi,
                h.size / (1024 * 1024),
                h.flags
            );
        }
        for ti in 0..mem_props.memory_type_count {
            let t = mem_props.memory_types[ti as usize];
            println!(
                "  type[{}]: heap={} flags={:?}",
                ti, t.heap_index, t.property_flags
            );
        }

        let all_bits = (1u32 << mem_props.memory_type_count) - 1;
        let device_local_idx = find_mem_type(
            &mem_props,
            all_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        )
        .ok_or("no DEVICE_LOCAL memory type")?;
        let host_visible_idx = find_mem_type(
            &mem_props,
            all_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .ok_or("no HOST_VISIBLE | HOST_COHERENT memory type")?;
        let is_discrete_vram_unmappable = !mem_props.memory_types[device_local_idx as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::HOST_VISIBLE);
        println!(
            "SELECTED_TYPES device_local={} host_visible={} vram_unmappable={}",
            device_local_idx, host_visible_idx, is_discrete_vram_unmappable
        );

        let avail_exts = unsafe { instance.enumerate_device_extension_properties(phys) }
            .map_err(|e| format!("enumerate_device_extension_properties: {e:?}"))?;
        let has_ext = |target: &CStr| {
            avail_exts.iter().any(|e| {
                let n = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                n == target
            })
        };
        let has_bda = has_ext(c"VK_KHR_buffer_device_address") || props.api_version >= vk::API_VERSION_1_2;
        let has_rt = !skip_rt
            && has_ext(c"VK_KHR_acceleration_structure")
            && has_ext(c"VK_KHR_ray_query");
        let has_rt_pipe_ext = !skip_rt
            && has_ext(c"VK_KHR_acceleration_structure")
            && has_ext(c"VK_KHR_ray_tracing_pipeline");

        let mut exts: Vec<*const std::ffi::c_char> = Vec::new();
        if has_ext(c"VK_KHR_buffer_device_address") {
            exts.push(c"VK_KHR_buffer_device_address".as_ptr());
        }
        if has_rt || has_rt_pipe_ext {
            exts.push(c"VK_KHR_acceleration_structure".as_ptr());
            if has_rt {
                exts.push(c"VK_KHR_ray_query".as_ptr());
            }
            if has_rt_pipe_ext {
                exts.push(c"VK_KHR_ray_tracing_pipeline".as_ptr());
            }
            if has_ext(c"VK_KHR_deferred_host_operations") {
                exts.push(c"VK_KHR_deferred_host_operations".as_ptr());
            }
        }

        let mut as_props = vk::PhysicalDeviceAccelerationStructurePropertiesKHR::default();
        let mut rtp_props = vk::PhysicalDeviceRayTracingPipelinePropertiesKHR::default();
        if has_rt || has_rt_pipe_ext {
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut as_props);
            if has_rt_pipe_ext {
                props2 = props2.push_next(&mut rtp_props);
            }
            unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
        }
        let scratch_align = as_props
            .min_acceleration_structure_scratch_offset_alignment
            .max(256) as u64;
        let sbt_handle_size = rtp_props.shader_group_handle_size.max(32);
        let sbt_handle_align = rtp_props.shader_group_handle_alignment.max(32);
        let sbt_base_align = rtp_props.shader_group_base_alignment.max(64);

        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qfam_idx as u32)
            .queue_priorities(&q_prio)];

        let mut avail_v12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut avail_v13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut avail_as = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default();
        let mut avail_rq = vk::PhysicalDeviceRayQueryFeaturesKHR::default();
        let mut avail_rtp = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default();
        let mut avail_f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut avail_v12)
            .push_next(&mut avail_v13);
        if has_rt || has_rt_pipe_ext {
            avail_f2 = avail_f2.push_next(&mut avail_as);
            if has_rt {
                avail_f2 = avail_f2.push_next(&mut avail_rq);
            }
            if has_rt_pipe_ext {
                avail_f2 = avail_f2.push_next(&mut avail_rtp);
            }
        }
        unsafe { instance.get_physical_device_features2(phys, &mut avail_f2) };

        let mut v12 = vk::PhysicalDeviceVulkan12Features::default()
            .buffer_device_address(has_bda && avail_v12.buffer_device_address == vk::TRUE)
            .host_query_reset(avail_v12.host_query_reset == vk::TRUE);
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(avail_v13.dynamic_rendering == vk::TRUE)
            .synchronization2(avail_v13.synchronization2 == vk::TRUE);
        let mut as_feats = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default()
            .acceleration_structure((has_rt || has_rt_pipe_ext) && avail_as.acceleration_structure == vk::TRUE);
        let mut rq_feats = vk::PhysicalDeviceRayQueryFeaturesKHR::default()
            .ray_query(has_rt && avail_rq.ray_query == vk::TRUE);
        let mut rtp_feats = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default()
            .ray_tracing_pipeline(has_rt_pipe_ext && avail_rtp.ray_tracing_pipeline == vk::TRUE);

        let mut dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_info)
            .enabled_extension_names(&exts)
            .push_next(&mut v12)
            .push_next(&mut v13);
        if has_rt || has_rt_pipe_ext {
            dev_info = dev_info.push_next(&mut as_feats);
            if has_rt {
                dev_info = dev_info.push_next(&mut rq_feats);
            }
            if has_rt_pipe_ext {
                dev_info = dev_info.push_next(&mut rtp_feats);
            }
        }

        let device = unsafe { instance.create_device(phys, &dev_info, None) }
            .map_err(|e| format!("vkCreateDevice: {e:?}"))?;
        let queue = unsafe { device.get_device_queue(qfam_idx as u32, 0) };
        let pool_ci = vk::CommandPoolCreateInfo::default()
            .queue_family_index(qfam_idx as u32)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&pool_ci, None) }
            .map_err(|e| format!("vkCreateCommandPool: {e:?}"))?;
        let accel_ext = acceleration_structure::Device::new(&instance, &device);
        let has_rt_pipe = has_rt_pipe_ext
            && avail_as.acceleration_structure == vk::TRUE
            && avail_rtp.ray_tracing_pipeline == vk::TRUE;
        let rt_pipe_ext = has_rt_pipe.then(|| ray_tracing_pipeline::Device::new(&instance, &device));

        Ok(Self {
            _lib: lib,
            _entry: entry,
            instance,
            _phys: phys,
            device,
            queue,
            cmd_pool,
            accel_ext,
            rt_pipe_ext,
            mem_props,
            timestamp_period_ns: props.limits.timestamp_period as f64,
            has_rt: has_rt && avail_as.acceleration_structure == vk::TRUE && avail_rq.ray_query == vk::TRUE,
            has_dynamic_rendering: avail_v13.dynamic_rendering == vk::TRUE,
            has_synchronization2: avail_v13.synchronization2 == vk::TRUE,
            sbt_handle_size,
            sbt_handle_align,
            sbt_base_align,
            device_local_idx,
            host_visible_idx,
            is_discrete_vram_unmappable,
            scratch_align,
        })
    }

    fn alloc_buf_on_type(
        &self,
        size: u64,
        usage: vk::BufferUsageFlags,
        preferred_idx: u32,
        required_flags: vk::MemoryPropertyFlags,
        prefer_without: vk::MemoryPropertyFlags,
    ) -> Result<BufAlloc, String> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buf = unsafe { self.device.create_buffer(&info, None) }
            .map_err(|e| format!("create_buffer: {e:?}"))?;
        let req = unsafe { self.device.get_buffer_memory_requirements(buf) };
        let mem_idx = if (req.memory_type_bits & (1u32 << preferred_idx)) != 0 {
            preferred_idx
        } else {
            find_mem_type(&self.mem_props, req.memory_type_bits, required_flags, prefer_without)
                .ok_or_else(|| format!("no matching memory type in bits=0x{:x}", req.memory_type_bits))?
        };
        let mut flags_info = vk::MemoryAllocateFlagsInfo::default()
            .flags(vk::MemoryAllocateFlags::DEVICE_ADDRESS);
        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size.max(size))
            .memory_type_index(mem_idx);
        if usage.contains(vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS) {
            alloc_info = alloc_info.push_next(&mut flags_info);
        }
        let mem = unsafe { self.device.allocate_memory(&alloc_info, None) }
            .map_err(|e| format!("allocate_memory(idx={mem_idx}, size={size}): {e:?}"))?;
        unsafe { self.device.bind_buffer_memory(buf, mem, 0) }
            .map_err(|e| format!("bind_buffer_memory: {e:?}"))?;
        Ok(BufAlloc { buf, mem, _size: size })
    }

    fn alloc_vram_buf(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<BufAlloc, String> {
        self.alloc_buf_on_type(
            size,
            usage,
            self.device_local_idx,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        )
    }

    fn alloc_host_buf(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<BufAlloc, String> {
        self.alloc_buf_on_type(
            size,
            usage,
            self.host_visible_idx,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
    }

    fn free_buf(&self, b: BufAlloc) {
        unsafe {
            self.device.destroy_buffer(b.buf, None);
            self.device.free_memory(b.mem, None);
        }
    }

    fn write_host(&self, b: &BufAlloc, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        let ptr = unsafe {
            self.device
                .map_memory(b.mem, 0, data.len() as u64, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| format!("map_memory(write): {e:?}"))?;
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
        unsafe { self.device.unmap_memory(b.mem) };
        Ok(())
    }

    fn read_host(&self, b: &BufAlloc, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        if len == 0 {
            return Ok(out);
        }
        let ptr = unsafe {
            self.device
                .map_memory(b.mem, 0, len as u64, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| format!("map_memory(read): {e:?}"))?;
        let range = [vk::MappedMemoryRange::default()
            .memory(b.mem)
            .offset(0)
            .size(vk::WHOLE_SIZE)];
        unsafe { self.device.invalidate_mapped_memory_ranges(&range) }
            .map_err(|e| format!("invalidate: {e:?}"))?;
        unsafe { std::ptr::copy_nonoverlapping(ptr as *const u8, out.as_mut_ptr(), len) };
        unsafe { self.device.unmap_memory(b.mem) };
        Ok(out)
    }

    fn copy_buf_sync(&self, src: &BufAlloc, dst: &BufAlloc, size: u64) -> Result<(), String> {
        self.submit_sync(|cb| {
            let reg = [vk::BufferCopy::default().size(size)];
            unsafe { self.device.cmd_copy_buffer(cb, src.buf, dst.buf, &reg) };
        })
    }

    fn buffer_va(&self, buf: vk::Buffer) -> u64 {
        let info = vk::BufferDeviceAddressInfo::default().buffer(buf);
        unsafe { self.device.get_buffer_device_address(&info) }
    }

    fn submit_sync<F: FnOnce(vk::CommandBuffer)>(&self, rec: F) -> Result<(), String> {
        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cb = unsafe { self.device.allocate_command_buffers(&alloc) }
            .map_err(|e| format!("allocate_command_buffers: {e:?}"))?[0];
        let beg = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe { self.device.begin_command_buffer(cb, &beg) }
            .map_err(|e| format!("begin_command_buffer: {e:?}"))?;
        rec(cb);
        unsafe { self.device.end_command_buffer(cb) }
            .map_err(|e| format!("end_command_buffer: {e:?}"))?;
        let cbs = [cb];
        let sub = [vk::SubmitInfo::default().command_buffers(&cbs)];
        let fence = unsafe { self.device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|e| format!("create_fence: {e:?}"))?;
        unsafe { self.device.queue_submit(self.queue, &sub, fence) }
            .map_err(|e| format!("queue_submit: {e:?}"))?;
        unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
            .map_err(|e| format!("wait_for_fences: {e:?}"))?;
        unsafe {
            self.device.destroy_fence(fence, None);
            self.device.free_command_buffers(self.cmd_pool, &cbs);
        }
        Ok(())
    }

    fn submit_timed<F: FnOnce(vk::CommandBuffer)>(
        &self,
        qp: vk::QueryPool,
        rec: F,
    ) -> Result<(f64, f64), String> {
        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cb = unsafe { self.device.allocate_command_buffers(&alloc) }
            .map_err(|e| format!("allocate_command_buffers: {e:?}"))?[0];
        let beg = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe { self.device.begin_command_buffer(cb, &beg) }
            .map_err(|e| format!("begin_command_buffer: {e:?}"))?;
        unsafe {
            self.device.cmd_reset_query_pool(cb, qp, 0, 2);
            self.device
                .cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, qp, 0);
        }
        rec(cb);
        unsafe {
            self.device
                .cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, qp, 1);
            self.device.end_command_buffer(cb)
        }
        .map_err(|e| format!("end_command_buffer: {e:?}"))?;

        let cbs = [cb];
        let sub = [vk::SubmitInfo::default().command_buffers(&cbs)];
        let fence = unsafe { self.device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|e| format!("create_fence: {e:?}"))?;
        let t0 = Instant::now();
        unsafe { self.device.queue_submit(self.queue, &sub, fence) }
            .map_err(|e| format!("queue_submit: {e:?}"))?;
        unsafe { self.device.wait_for_fences(&[fence], true, u64::MAX) }
            .map_err(|e| format!("wait_for_fences: {e:?}"))?;
        let wall_us = t0.elapsed().as_secs_f64() * 1_000_000.0;

        let mut ts = [0u64; 2];
        unsafe {
            self.device.get_query_pool_results(
                qp,
                0,
                &mut ts,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
            )
        }
        .map_err(|e| format!("get_query_pool_results: {e:?}"))?;

        unsafe {
            self.device.destroy_fence(fence, None);
            self.device.free_command_buffers(self.cmd_pool, &cbs);
        }

        if ts[1] < ts[0] {
            return Err(format!(
                "timestamp went backwards or zeroed: start={} end={}",
                ts[0], ts[1]
            ));
        }
        let ticks = ts[1] - ts[0];
        if ticks == 0 {
            return Err(format!(
                "timestamp delta is 0 (start={} end={}); GPU timestamp did not advance",
                ts[0], ts[1]
            ));
        }
        let gpu_us = (ticks as f64) * self.timestamp_period_ns / 1000.0;
        Ok((gpu_us, wall_us))
    }

    fn create_shader(&self, spv: &[u8]) -> Result<vk::ShaderModule, String> {
        let words: Vec<u32> = spv
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let ci = vk::ShaderModuleCreateInfo::default().code(&words);
        unsafe { self.device.create_shader_module(&ci, None) }
            .map_err(|e| format!("create_shader_module: {e:?}"))
    }
}

impl Drop for VkCtx {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn assemble(b: Builder) -> Vec<u8> {
    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn median_and_p95(samples: &mut [f64]) -> (f64, f64) {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mid = samples.len() / 2;
    let med = if samples.len() % 2 == 1 {
        samples[mid]
    } else {
        0.5 * (samples[mid - 1] + samples[mid])
    };
    let p95_idx = ((samples.len() - 1) * 95) / 100;
    (med, samples[p95_idx])
}

// ── SPIR-V Shaders ──────────────────────────────────────────────────────────────

/// W1/W2 Compute shader:
///   Binding 0 (UBO):  uvec4 params; (params.x = iters, params.y = unused)
///   Binding 1 (SSBO): float src[];
///   Binding 2 (SSBO): float dst[];
/// Loop: acc = src[gid]; for i in 0..iters { acc = acc * 1.0001 + 0.0002; } dst[gid] = acc;
fn spv_compute_fma() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3u = b.type_vector(u32_t, 3);
    let v4u = b.type_vector(u32_t, 4);

    let ubo_st = b.type_struct([v4u]);
    b.decorate(ubo_st, Decoration::Block, []);
    b.member_decorate(ubo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_st);
    let p_ubo_v4u = b.type_pointer(None, StorageClass::Uniform, v4u);
    let v_ubo = b.variable(p_ubo, None, StorageClass::Uniform, None);
    b.decorate(v_ubo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ubo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let rarr = b.type_runtime_array(f32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rarr]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_t);

    let v_src = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_src, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_src, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let v_dst = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_dst, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_dst, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_scale = b.constant_bit32(f32_t, 1.0001f32.to_bits());
    let c_bias = b.constant_bit32(f32_t, 0.0002f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    let entry_lbl = b.begin_block(None).unwrap();

    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let pu = b.access_chain(p_ubo_v4u, None, v_ubo, [c0]).unwrap();
    let uval = b.load(v4u, None, pu, None, []).unwrap();
    let iters = b.composite_extract(u32_t, None, uval, [0]).unwrap();
    let p_in = b.access_chain(p_f32, None, v_src, [c0, gx]).unwrap();
    let x0 = b.load(f32_t, None, p_in, None, []).unwrap();

    let hdr_lbl = b.id();
    let body_lbl = b.id();
    let cont_lbl = b.id();
    let merge_lbl = b.id();

    b.branch(hdr_lbl).unwrap();
    b.begin_block(Some(hdr_lbl)).unwrap();
    let i_phi_id = b.id();
    let acc_phi_id = b.id();
    let i_next_id = b.id();
    let acc_next_id = b.id();
    b.phi(u32_t, Some(i_phi_id), [(c0, entry_lbl), (i_next_id, cont_lbl)])
        .unwrap();
    b.phi(f32_t, Some(acc_phi_id), [(x0, entry_lbl), (acc_next_id, cont_lbl)])
        .unwrap();
    let cond = b.u_less_than(bool_t, None, i_phi_id, iters).unwrap();
    b.loop_merge(merge_lbl, cont_lbl, LoopControl::NONE, []).unwrap();
    b.branch_conditional(cond, body_lbl, merge_lbl, []).unwrap();

    b.begin_block(Some(body_lbl)).unwrap();
    let prod = b.f_mul(f32_t, None, acc_phi_id, c_scale).unwrap();
    b.f_add(f32_t, Some(acc_next_id), prod, c_bias).unwrap();
    b.branch(cont_lbl).unwrap();

    b.begin_block(Some(cont_lbl)).unwrap();
    b.i_add(u32_t, Some(i_next_id), i_phi_id, c1).unwrap();
    b.branch(hdr_lbl).unwrap();

    b.begin_block(Some(merge_lbl)).unwrap();
    let p_out = b.access_chain(p_f32, None, v_dst, [c0, gx]).unwrap();
    b.store(p_out, acc_phi_id, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::GLCompute,
        m,
        "main",
        [v_ubo, v_src, v_dst, v_gid],
    );
    b.execution_mode(
        m,
        rspirv::spirv::ExecutionMode::LocalSize,
        [COMPUTE_WORKGROUP_SIZE, 1, 1],
    );
    assemble(b)
}

fn spv_pos_col_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let p_in3 = b.type_pointer(None, StorageClass::Input, v3f);
    let p_in4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_pos = b.variable(p_in3, None, StorageClass::Input, None);
    let in_col = b.variable(p_in4, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.load(v3f, None, in_pos, None, []).unwrap();
    let x = b.composite_extract(f32_t, None, p, [0]).unwrap();
    let y = b.composite_extract(f32_t, None, p, [1]).unwrap();
    let z = b.composite_extract(f32_t, None, p, [2]).unwrap();
    let pos4 = b.composite_construct(v4f, None, [x, y, z, cf1]).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [in_pos, in_col, out_pos, out_col],
    );
    assemble(b)
}

fn spv_col_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_in = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let v_in = b.variable(p_in, None, StorageClass::Input, None);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_in, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let c = b.load(v4f, None, v_in, None, []).unwrap();
    b.store(v_out, c, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_in, v_out]);
    assemble(b)
}

fn spv_ray_query_comp() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_query");
    b.capability(Capability::Shader);
    b.capability(Capability::RayQueryKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();
    let rq_t = b.type_ray_query_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_rq = b.type_pointer(None, StorageClass::Function, rq_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let arr_in = b.type_runtime_array(v4f);
    b.decorate(arr_in, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st_in = b.type_struct([arr_in]);
    b.decorate(st_in, Decoration::Block, []);
    b.member_decorate(st_in, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_in = b.type_pointer(None, StorageClass::StorageBuffer, st_in);
    let p_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let ssbo_rays = b.variable(p_st_in, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_rays, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_rays, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let arr_out = b.type_runtime_array(u32_t);
    b.decorate(arr_out, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_out = b.type_struct([arr_out]);
    b.decorate(st_out, Decoration::Block, []);
    b.member_decorate(st_out, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_out = b.type_pointer(None, StorageClass::StorageBuffer, st_out);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo_out = b.variable(p_st_out, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let c_true = b.constant_true(bool_t);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir = b.constant_composite(v3f, [cf0, cf0, cfn1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let v_rq = b.variable(p_rq, None, StorageClass::Function, None);
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let idx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let pr = b.access_chain(p_v4f, None, ssbo_rays, [c0, idx]).unwrap();
    let r4 = b.load(v4f, None, pr, None, []).unwrap();
    let rx = b.composite_extract(f32_t, None, r4, [0]).unwrap();
    let ry = b.composite_extract(f32_t, None, r4, [1]).unwrap();
    let rz = b.composite_extract(f32_t, None, r4, [2]).unwrap();
    let orig = b.composite_construct(v3f, None, [rx, ry, rz]).unwrap();
    b.ray_query_initialize_khr(v_rq, accel, c0, cmask, orig, ctmin, dir, ctmax)
        .unwrap();
    let lh = b.id();
    let lb = b.id();
    let lc = b.id();
    let lm = b.id();
    b.branch(lh).unwrap();
    b.begin_block(Some(lh)).unwrap();
    let proc = b.ray_query_proceed_khr(bool_t, None, v_rq).unwrap();
    b.loop_merge(lm, lc, LoopControl::NONE, [])
        .unwrap();
    b.branch_conditional(proc, lb, lm, []).unwrap();
    b.begin_block(Some(lb)).unwrap();
    b.ray_query_confirm_intersection_khr(v_rq).unwrap();
    b.branch(lc).unwrap();
    b.begin_block(Some(lc)).unwrap();
    b.branch(lh).unwrap();
    b.begin_block(Some(lm)).unwrap();
    let hit_ty = b
        .ray_query_get_intersection_type_khr(u32_t, None, v_rq, c_true)
        .unwrap();
    let hit = b.i_not_equal(bool_t, None, hit_ty, c0).unwrap();
    let res = b.select(u32_t, None, hit, c1, c0).unwrap();
    let po = b.access_chain(p_u32, None, ssbo_out, [c0, idx]).unwrap();
    b.store(po, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        m,
        "main",
        [v_as, ssbo_rays, ssbo_out, v_gid],
    );
    b.execution_mode(
        m,
        rspirv::spirv::ExecutionMode::LocalSize,
        [COMPUTE_WORKGROUP_SIZE, 1, 1],
    );
    assemble(b)
}

fn spv_w9_raygen() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3u = b.type_vector(u32_t, 3);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let arr_in = b.type_runtime_array(v4f);
    b.decorate(arr_in, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st_in = b.type_struct([arr_in]);
    b.decorate(st_in, Decoration::Block, []);
    b.member_decorate(st_in, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_in = b.type_pointer(None, StorageClass::StorageBuffer, st_in);
    let p_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let ssbo_rays = b.variable(p_st_in, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_rays, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_rays, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let arr_out = b.type_runtime_array(u32_t);
    b.decorate(arr_out, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_out = b.type_struct([arr_out]);
    b.decorate(st_out, Decoration::Block, []);
    b.member_decorate(st_out, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_out = b.type_pointer(None, StorageClass::StorageBuffer, st_out);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo_out = b.variable(p_st_out, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);

    let p_in3u = b.type_pointer(None, StorageClass::Input, v3u);
    let v_lid = b.variable(p_in3u, None, StorageClass::Input, None);
    let v_lsz = b.variable(p_in3u, None, StorageClass::Input, None);
    b.decorate(v_lid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchIdKHR)]);
    b.decorate(v_lsz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchSizeKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir = b.constant_composite(v3f, [cf0, cf0, cfn1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let lid = b.load(v3u, None, v_lid, None, []).unwrap();
    let lsz = b.load(v3u, None, v_lsz, None, []).unwrap();
    let lx = b.composite_extract(u32_t, None, lid, [0]).unwrap();
    let ly = b.composite_extract(u32_t, None, lid, [1]).unwrap();
    let lw = b.composite_extract(u32_t, None, lsz, [0]).unwrap();
    let row_off = b.i_mul(u32_t, None, ly, lw).unwrap();
    let idx = b.i_add(u32_t, None, row_off, lx).unwrap();
    let pr = b.access_chain(p_v4f, None, ssbo_rays, [c0, idx]).unwrap();
    let r4 = b.load(v4f, None, pr, None, []).unwrap();
    let rx = b.composite_extract(f32_t, None, r4, [0]).unwrap();
    let ry = b.composite_extract(f32_t, None, r4, [1]).unwrap();
    let rz = b.composite_extract(f32_t, None, r4, [2]).unwrap();
    let orig = b.composite_construct(v3f, None, [rx, ry, rz]).unwrap();
    b.store(v_pay, c0, None, []).unwrap();
    b.trace_ray_khr(accel, c1, cmask, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay)
        .unwrap();
    let hit = b.load(u32_t, None, v_pay, None, []).unwrap();
    let po = b.access_chain(p_u32, None, ssbo_out, [c0, idx]).unwrap();
    b.store(po, hit, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::RayGenerationKHR,
        m,
        "main",
        [v_as, ssbo_rays, ssbo_out, v_pay, v_lid, v_lsz],
    );
    assemble(b)
}

fn spv_w9_miss() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    let c0 = b.constant_bit32(u32_t, 0);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, c0, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::MissKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_w9_closest_hit() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    let c1 = b.constant_bit32(u32_t, 1);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, c1, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_w13_closest_hit() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let mat4x3_t = b.type_matrix(v3f, 4);

    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);

    let p_mat = b.type_pointer(None, StorageClass::Input, mat4x3_t);
    let v_o2w = b.variable(p_mat, None, StorageClass::Input, None);
    b.decorate(v_o2w, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::ObjectToWorldKHR)]);
    let v_w2o = b.variable(p_mat, None, StorageClass::Input, None);
    b.decorate(v_w2o, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorldToObjectKHR)]);

    let f4 = b.constant_bit32(f32_t, 4.0f32.to_bits());
    let f8 = b.constant_bit32(f32_t, 8.0f32.to_bits());
    let f_half = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let u8_c = b.constant_bit32(u32_t, 8);
    let u16_c = b.constant_bit32(u32_t, 16);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let o2w = b.load(mat4x3_t, None, v_o2w, None, []).unwrap();
    let w2o = b.load(mat4x3_t, None, v_w2o, None, []).unwrap();
    let o2w_c0 = b.composite_extract(v3f, None, o2w, [0]).unwrap();
    let o2w_c3 = b.composite_extract(v3f, None, o2w, [3]).unwrap();
    let w2o_c0 = b.composite_extract(v3f, None, w2o, [0]).unwrap();
    let w2o_c3 = b.composite_extract(v3f, None, w2o, [3]).unwrap();

    let sx = b.composite_extract(f32_t, None, o2w_c0, [0]).unwrap();
    let inv_sx = b.composite_extract(f32_t, None, w2o_c0, [0]).unwrap();
    let ox = b.composite_extract(f32_t, None, o2w_c3, [0]).unwrap();
    let oy = b.composite_extract(f32_t, None, o2w_c3, [1]).unwrap();
    let wx = b.composite_extract(f32_t, None, w2o_c3, [0]).unwrap();
    let wy = b.composite_extract(f32_t, None, w2o_c3, [1]).unwrap();

    // u_o2w = uint((ox * 4 + 4) + (oy * 4 + 4) * 8 + 0.5)
    let ox4 = b.f_mul(f32_t, None, ox, f4).unwrap();
    let cx = b.f_add(f32_t, None, ox4, f4).unwrap();
    let oy4 = b.f_mul(f32_t, None, oy, f4).unwrap();
    let cy = b.f_add(f32_t, None, oy4, f4).unwrap();
    let cy8 = b.f_mul(f32_t, None, cy, f8).unwrap();
    let o_idx_f = b.f_add(f32_t, None, cx, cy8).unwrap();
    let o_idx_r = b.f_add(f32_t, None, o_idx_f, f_half).unwrap();
    let u_o2w = b.convert_f_to_u(u32_t, None, o_idx_r).unwrap();

    // u_w2o = uint((4 - wx) + (4 - wy) * 8 + 0.5)
    let wcx = b.f_sub(f32_t, None, f4, wx).unwrap();
    let wcy = b.f_sub(f32_t, None, f4, wy).unwrap();
    let wcy8 = b.f_mul(f32_t, None, wcy, f8).unwrap();
    let w_idx_f = b.f_add(f32_t, None, wcx, wcy8).unwrap();
    let w_idx_r = b.f_add(f32_t, None, w_idx_f, f_half).unwrap();
    let u_w2o = b.convert_f_to_u(u32_t, None, w_idx_r).unwrap();

    let s_prod = b.f_mul(f32_t, None, sx, inv_sx).unwrap();
    let s_round = b.f_add(f32_t, None, s_prod, f_half).unwrap();
    let u_scale = b.convert_f_to_u(u32_t, None, s_round).unwrap();

    let p_hi = b.shift_left_logical(u32_t, None, u_scale, u16_c).unwrap();
    let p_mid = b.shift_left_logical(u32_t, None, u_o2w, u8_c).unwrap();
    let p_01 = b.bitwise_or(u32_t, None, p_hi, p_mid).unwrap();
    let packed = b.bitwise_or(u32_t, None, p_01, u_w2o).unwrap();

    b.store(v_pay, packed, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_pay, v_o2w, v_w2o]);
    assemble(b)
}

fn spv_w10_raygen() -> Vec<u8> {
    spv_rt_raygen_with_mask(0x01)
}

fn spv_rt_raygen_with_mask(cull_mask: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3u = b.type_vector(u32_t, 3);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let arr_in = b.type_runtime_array(v4f);
    b.decorate(arr_in, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st_in = b.type_struct([arr_in]);
    b.decorate(st_in, Decoration::Block, []);
    b.member_decorate(st_in, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_in = b.type_pointer(None, StorageClass::StorageBuffer, st_in);
    let p_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let ssbo_rays = b.variable(p_st_in, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_rays, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_rays, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let arr_out = b.type_runtime_array(u32_t);
    b.decorate(arr_out, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st_out = b.type_struct([arr_out]);
    b.decorate(st_out, Decoration::Block, []);
    b.member_decorate(st_out, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_out = b.type_pointer(None, StorageClass::StorageBuffer, st_out);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo_out = b.variable(p_st_out, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);

    let p_in3u = b.type_pointer(None, StorageClass::Input, v3u);
    let v_lid = b.variable(p_in3u, None, StorageClass::Input, None);
    let v_lsz = b.variable(p_in3u, None, StorageClass::Input, None);
    b.decorate(v_lid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchIdKHR)]);
    b.decorate(v_lsz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchSizeKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cmask_prim = b.constant_bit32(u32_t, cull_mask);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir = b.constant_composite(v3f, [cf0, cf0, cfn1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let lid = b.load(v3u, None, v_lid, None, []).unwrap();
    let lsz = b.load(v3u, None, v_lsz, None, []).unwrap();
    let lx = b.composite_extract(u32_t, None, lid, [0]).unwrap();
    let ly = b.composite_extract(u32_t, None, lid, [1]).unwrap();
    let lw = b.composite_extract(u32_t, None, lsz, [0]).unwrap();
    let row_off = b.i_mul(u32_t, None, ly, lw).unwrap();
    let idx = b.i_add(u32_t, None, row_off, lx).unwrap();
    let pr = b.access_chain(p_v4f, None, ssbo_rays, [c0, idx]).unwrap();
    let r4 = b.load(v4f, None, pr, None, []).unwrap();
    let rx = b.composite_extract(f32_t, None, r4, [0]).unwrap();
    let ry = b.composite_extract(f32_t, None, r4, [1]).unwrap();
    let rz = b.composite_extract(f32_t, None, r4, [2]).unwrap();
    let orig = b.composite_construct(v3f, None, [rx, ry, rz]).unwrap();
    b.store(v_pay, c0, None, []).unwrap();
    b.trace_ray_khr(accel, c1, cmask_prim, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay)
        .unwrap();
    let res = b.load(u32_t, None, v_pay, None, []).unwrap();
    let po = b.access_chain(p_u32, None, ssbo_out, [c0, idx]).unwrap();
    b.store(po, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::RayGenerationKHR,
        m,
        "main",
        [v_as, ssbo_rays, ssbo_out, v_pay, v_lid, v_lsz],
    );
    assemble(b)
}

fn spv_write_incoming_payload(model: ExecutionModel, val: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    let c_val = b.constant_bit32(u32_t, val);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, c_val, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(model, m, "main", [v_pay]);
    assemble(b)
}

fn spv_w10_miss(val: u32) -> Vec<u8> {
    spv_write_incoming_payload(ExecutionModel::MissKHR, val)
}

fn spv_w10_closest_hit() -> Vec<u8> {
    spv_closest_hit_shadow([0.0, 0.0, 1.0])
}

fn spv_closest_hit_shadow(shadow_dir: [f32; 3]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_pay_in = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, u32_t);
    let v_pay_in = b.variable(p_pay_in, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay_in, Decoration::Location, [Operand::LiteralBit32(0)]);

    let p_pay_sh = b.type_pointer(None, StorageClass::RayPayloadKHR, u32_t);
    let v_pay_sh = b.variable(p_pay_sh, None, StorageClass::RayPayloadKHR, None);
    b.decorate(v_pay_sh, Decoration::Location, [Operand::LiteralBit32(1)]);

    let p_in_v3f = b.type_pointer(None, StorageClass::Input, v3f);
    let v_orig = b.variable(p_in_v3f, None, StorageClass::Input, None);
    b.decorate(v_orig, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorldRayOriginKHR)]);
    let v_dir = b.variable(p_in_v3f, None, StorageClass::Input, None);
    b.decorate(v_dir, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorldRayDirectionKHR)]);

    let p_in_f32 = b.type_pointer(None, StorageClass::Input, f32_t);
    let v_tmax = b.variable(p_in_f32, None, StorageClass::Input, None);
    b.decorate(v_tmax, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::RayTmaxKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_shadowed = b.constant_bit32(u32_t, 2);
    // TerminateOnFirstHitKHR (0x4) | SkipClosestHitShaderKHR (0x8) = 0x0c
    let c_flags = b.constant_bit32(u32_t, 0x0c);
    let cmask_occ = b.constant_bit32(u32_t, 0x02);
    let csx = b.constant_bit32(f32_t, shadow_dir[0].to_bits());
    let csy = b.constant_bit32(f32_t, shadow_dir[1].to_bits());
    let csz = b.constant_bit32(f32_t, shadow_dir[2].to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.01f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let sdir = b.constant_composite(v3f, [csx, csy, csz]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let orig = b.load(v3f, None, v_orig, None, []).unwrap();
    let dir = b.load(v3f, None, v_dir, None, []).unwrap();
    let t = b.load(f32_t, None, v_tmax, None, []).unwrap();
    let delta = b.vector_times_scalar(v3f, None, dir, t).unwrap();
    let hit_pos = b.f_add(v3f, None, orig, delta).unwrap();
    b.store(v_pay_sh, c_shadowed, None, []).unwrap();
    b.trace_ray_khr(accel, c_flags, cmask_occ, c0, c0, c1, hit_pos, ctmin, sdir, ctmax, v_pay_sh)
        .unwrap();
    let sh_res = b.load(u32_t, None, v_pay_sh, None, []).unwrap();
    b.store(v_pay_in, sh_res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::ClosestHitKHR,
        m,
        "main",
        [v_as, v_pay_in, v_pay_sh, v_orig, v_dir, v_tmax],
    );
    assemble(b)
}

// ── Workload Runners ────────────────────────────────────────────────────────────

fn cpu_fma(mut x: f32, iters: u32) -> f32 {
    for _ in 0..iters {
        x = x * 1.0001 + 0.0002;
    }
    x
}

fn verify_heap_contract(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.is_discrete_vram_unmappable {
        println!(
            "HEAP_CHECK skipped map-fail probe (selected device_local type {} is ReBAR/HOST_VISIBLE on this driver)",
            ctx.device_local_idx
        );
        return Ok(());
    }
    let test_vram = ctx.alloc_vram_buf(4096, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let map_res = unsafe {
        ctx.device
            .map_memory(test_vram.mem, 0, 4096, vk::MemoryMapFlags::empty())
    };
    ctx.free_buf(test_vram);
    match map_res {
        Err(vk::Result::ERROR_MEMORY_MAP_FAILED) => {
            println!("HEAP_CHECK pure_device_local_map=VK_ERROR_MEMORY_MAP_FAILED PASS");
            Ok(())
        }
        Ok(_) => Err("pure DEVICE_LOCAL buffer unexpectedly mapped cleanly".into()),
        Err(other) => Err(format!(
            "expected VK_ERROR_MEMORY_MAP_FAILED on pure DEVICE_LOCAL, got {other:?}"
        )),
    }
}

fn run_compute_and_calibration(
    ctx: &VkCtx,
    salt: f32,
    timed_runs: usize,
    do_calibration: bool,
) -> Result<(), String> {
    let byte_len = (COMPUTE_ELEMS * 4) as u64;
    let stage_in = ctx.alloc_host_buf(byte_len, vk::BufferUsageFlags::TRANSFER_SRC)?;
    let stage_out = ctx.alloc_host_buf(byte_len, vk::BufferUsageFlags::TRANSFER_DST)?;
    let vram_in = ctx.alloc_vram_buf(
        byte_len,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_out = ctx.alloc_vram_buf(
        byte_len,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
    )?;
    let ubo = ctx.alloc_host_buf(64, vk::BufferUsageFlags::UNIFORM_BUFFER)?;

    let mut in_floats = Vec::with_capacity(COMPUTE_ELEMS);
    let mut in_bytes = Vec::with_capacity(byte_len as usize);
    for i in 0..COMPUTE_ELEMS {
        let v = salt + ((i % 97) as f32) * 0.005;
        in_floats.push(v);
        in_bytes.extend_from_slice(&v.to_le_bytes());
    }
    ctx.write_host(&stage_in, &in_bytes)?;
    ctx.copy_buf_sync(&stage_in, &vram_in, byte_len)?;

    let cold_t0 = Instant::now();
    let spv = spv_compute_fma();
    let cs = ctx.create_shader(&spv)?;
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("create_pl: {e:?}"))?;
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(cs)
        .name(c"main");
    let cpi = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(pl);
    let pipe = unsafe { ctx.device.create_compute_pipelines(vk::PipelineCache::null(), &[cpi], None) }
        .map_err(|(_, e)| format!("create_compute_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm =
        unsafe { ctx.device.create_compute_pipelines(vk::PipelineCache::null(), &[cpi], None) }
            .map_err(|(_, e)| format!("create_compute_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let pool_sizes = [
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::UNIFORM_BUFFER,
            descriptor_count: 1,
        },
        vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 2,
        },
    ];
    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&pool_sizes),
            None,
        )
    }
    .map_err(|e| format!("create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("alloc_dset: {e:?}"))?[0];

    let ubo_bi = [vk::DescriptorBufferInfo::default().buffer(ubo.buf).range(64)];
    let in_bi = [vk::DescriptorBufferInfo::default()
        .buffer(vram_in.buf)
        .range(byte_len)];
    let out_bi = [vk::DescriptorBufferInfo::default()
        .buffer(vram_out.buf)
        .range(byte_len)];
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .buffer_info(&ubo_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&in_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&out_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("create_query_pool: {e:?}"))?;

    let groups = (COMPUTE_ELEMS as u32) / COMPUTE_WORKGROUP_SIZE;
    let set_iters = |iters: u32| -> Result<(), String> {
        let mut ubo_bytes = [0u8; 16];
        ubo_bytes[0..4].copy_from_slice(&iters.to_le_bytes());
        ctx.write_host(&ubo, &ubo_bytes)
    };
    let run_once = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[dset], &[]);
            ctx.device.cmd_dispatch(cb, groups, 1, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    if do_calibration {
        set_iters(256)?;
        let _ = run_once()?;
        let (gpu_256_a, wall_256_a) = run_once()?;
        set_iters(1024)?;
        let (gpu_1024_a, wall_1024_a) = run_once()?;
        set_iters(256)?;
        let (gpu_256_b, _) = run_once()?;
        set_iters(1024)?;
        let (gpu_1024_b, _) = run_once()?;
        let g256 = 0.5 * (gpu_256_a + gpu_256_b);
        let g1024 = 0.5 * (gpu_1024_a + gpu_1024_b);
        let ratio = g1024 / g256;
        println!(
            "W1_CALIBRATION gpu_256_us={:.2} gpu_1024_us={:.2} scaling_ratio={:.2}x wall_256_us={:.1} wall_1024_us={:.1} PASS",
            g256, g1024, ratio, wall_256_a, wall_1024_a
        );
        if ratio < 1.5 {
            return Err(format!(
                "timestamp calibration failed: 4x ALU work gave scaling ratio {ratio:.2}x"
            ));
        }
    }

    let iters = 64u32;
    set_iters(iters)?;
    for _ in 0..5.min(timed_runs) {
        let _ = run_once()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_once()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    ctx.copy_buf_sync(&vram_out, &stage_out, byte_len)?;
    let got_bytes = ctx.read_host(&stage_out, byte_len as usize)?;
    let mut max_err = 0.0f32;
    for (i, chunk) in got_bytes.chunks_exact(4).enumerate() {
        let got = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let exp = cpu_fma(in_floats[i], iters);
        let err = (got - exp).abs();
        if err > max_err {
            max_err = err;
        }
        if !got.is_finite() || err > 1e-2 {
            return Err(format!(
                "W2 verify failed at idx={i}: got={got} exp={exp} err={err}"
            ));
        }
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    // 2 FLOPs (mul + add) per iters per element
    let gflops = (COMPUTE_ELEMS as f64 * (iters as f64) * 2.0) / (gpu_med * 1e3);
    println!(
        "W2_COMPUTE cold_compile_us={:.1} warm_compile_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} gflops={:.2} max_err={:.6} PASS",
        cold_compile_us, warm_compile_us, gpu_med, gpu_p95, wall_med, wall_p95, gflops, max_err
    );

    if do_calibration {
        const SUSTAINED_DISPATCHES: usize = 16;
        let run_sustained = || -> Result<(f64, f64), String> {
            ctx.submit_timed(qp, |cb| unsafe {
                ctx.device
                    .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
                ctx.device
                    .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[dset], &[]);
                for _ in 0..SUSTAINED_DISPATCHES {
                    ctx.device.cmd_dispatch(cb, groups, 1, 1);
                }
                let mb = [vk::MemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
                ctx.device.cmd_pipeline_barrier(
                    cb,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &mb,
                    &[],
                    &[],
                );
            })
        };
        for _ in 0..3 {
            let _ = run_sustained()?;
        }
        let mut s_gpu = Vec::with_capacity(20);
        let mut s_wall = Vec::with_capacity(20);
        for _ in 0..20 {
            let (g, w) = run_sustained()?;
            s_gpu.push(g);
            s_wall.push(w);
        }
        let (sg_med, sg_p95) = median_and_p95(&mut s_gpu);
        let (sw_med, _) = median_and_p95(&mut s_wall);
        let sgflops = (COMPUTE_ELEMS as f64 * (iters as f64) * 2.0 * (SUSTAINED_DISPATCHES as f64))
            / (sg_med * 1e3);
        println!(
            "W5_SUSTAINED_COMPUTE dispatches={} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} gflops={:.2} PASS",
            SUSTAINED_DISPATCHES, sg_med, sg_p95, sw_med, sgflops
        );
    }

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs, None);
    }
    ctx.free_buf(ubo);
    ctx.free_buf(vram_out);
    ctx.free_buf(vram_in);
    ctx.free_buf(stage_out);
    ctx.free_buf(stage_in);
    Ok(())
}

fn run_graphics(
    ctx: &VkCtx,
    salt_byte: u8,
    timed_runs: usize,
) -> Result<(), String> {
    let col_r_byte = 32u8.wrapping_add(salt_byte.wrapping_mul(37)) | 0x40;
    let col_g_byte = 64u8.wrapping_add(salt_byte.wrapping_mul(53)) | 0x20;
    let col_b_byte = 200u8;
    let tri_col = [
        col_r_byte as f32 / 255.0,
        col_g_byte as f32 / 255.0,
        col_b_byte as f32 / 255.0,
        1.0f32,
    ];

    // 1024 indexed triangles in a centered quad [-0.5, 0.5] x [-0.5, 0.5] so
    // corners stay clear color (16, 24, 32, 255) and center hits the triangle color!
    let mut verts: Vec<[f32; 7]> = Vec::with_capacity(GFX_TRIS() * 3);
    let mut idxs: Vec<u32> = Vec::with_capacity(GFX_TRIS() * 3);
    for t in 0..GFX_TRIS() {
        let base = (t * 3) as u32;
        if t % 2 == 0 {
            verts.push([-0.5, -0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
            verts.push([0.5, -0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
            verts.push([0.5, 0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
        } else {
            verts.push([-0.5, -0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
            verts.push([0.5, 0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
            verts.push([-0.5, 0.5, 0.0, tri_col[0], tri_col[1], tri_col[2], tri_col[3]]);
        }
        idxs.push(base);
        idxs.push(base + 1);
        idxs.push(base + 2);
    }
    let vbytes: Vec<u8> = verts
        .iter()
        .flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes()))
        .collect();
    let ibytes: Vec<u8> = idxs.iter().flat_map(|i| i.to_le_bytes()).collect();

    let stage_vb = ctx.alloc_host_buf(vbytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    let stage_ib = ctx.alloc_host_buf(ibytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&stage_vb, &vbytes)?;
    ctx.write_host(&stage_ib, &ibytes)?;

    let vram_vb = ctx.alloc_vram_buf(
        vbytes.len() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_ib = ctx.alloc_vram_buf(
        ibytes.len() as u64,
        vk::BufferUsageFlags::INDEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&stage_vb, &vram_vb, vbytes.len() as u64)?;
    ctx.copy_buf_sync(&stage_ib, &vram_ib, ibytes.len() as u64)?;

    let img_ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .extent(vk::Extent3D {
            width: GFX_WIDTH(),
            height: GFX_HEIGHT(),
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let img = unsafe { ctx.device.create_image(&img_ci, None) }
        .map_err(|e| format!("create_image: {e:?}"))?;
    let ireq = unsafe { ctx.device.get_image_memory_requirements(img) };
    let imem_idx = find_mem_type(
        &ctx.mem_props,
        ireq.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
        vk::MemoryPropertyFlags::HOST_VISIBLE,
    )
    .ok_or("no DEVICE_LOCAL memory type for color image")?;
    let img_mem = unsafe {
        ctx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(ireq.size)
                .memory_type_index(imem_idx),
            None,
        )
    }
    .map_err(|e| format!("allocate_memory(img): {e:?}"))?;
    unsafe { ctx.device.bind_image_memory(img, img_mem, 0) }
        .map_err(|e| format!("bind_image_memory: {e:?}"))?;

    let iv = unsafe {
        ctx.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    }
    .map_err(|e| format!("create_image_view: {e:?}"))?;

    let att = [vk::AttachmentDescription::default()
        .format(vk::Format::R8G8B8A8_UNORM)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)];
    let color_ref = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let subpass = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref)];
    let rp = unsafe {
        ctx.device.create_render_pass(
            &vk::RenderPassCreateInfo::default()
                .attachments(&att)
                .subpasses(&subpass),
            None,
        )
    }
    .map_err(|e| format!("create_render_pass: {e:?}"))?;
    let fb = unsafe {
        ctx.device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(rp)
                .attachments(&[iv])
                .width(GFX_WIDTH())
                .height(GFX_HEIGHT())
                .layers(1),
            None,
        )
    }
    .map_err(|e| format!("create_framebuffer: {e:?}"))?;

    let cold_t0 = Instant::now();
    let vs = ctx.create_shader(&spv_pos_col_vs())?;
    let fs = ctx.create_shader(&spv_col_fs())?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("create_pl(gfx): {e:?}"))?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let v_bind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(28)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let v_attr = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32B32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32B32A32_SFLOAT)
            .offset(12),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&v_bind)
        .vertex_attribute_descriptions(&v_attr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default();
    let cb_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cb_att);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let gpi = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb_st)
        .dynamic_state(&dyn_st)
        .layout(pl)
        .render_pass(rp)
        .subpass(0);
    let pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpi], None)
    }
    .map_err(|(_, e)| format!("create_graphics_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpi], None)
    }
    .map_err(|(_, e)| format!("create_graphics_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("create_qp(gfx): {e:?}"))?;

    let clear_col = [16.0 / 255.0, 24.0 / 255.0, 32.0 / 255.0, 1.0];
    let clear = [vk::ClearValue {
        color: vk::ClearColorValue { float32: clear_col },
    }];
    let vp = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: GFX_WIDTH() as f32,
        height: GFX_HEIGHT() as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D {
            width: GFX_WIDTH(),
            height: GFX_HEIGHT(),
        },
    }];

    let run_draw = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            let rpb = vk::RenderPassBeginInfo::default()
                .render_pass(rp)
                .framebuffer(fb)
                .render_area(sc[0])
                .clear_values(&clear);
            ctx.device
                .cmd_begin_render_pass(cb, &rpb, vk::SubpassContents::INLINE);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device
                .cmd_bind_vertex_buffers(cb, 0, &[vram_vb.buf], &[0]);
            ctx.device
                .cmd_bind_index_buffer(cb, vram_ib.buf, 0, vk::IndexType::UINT32);
            ctx.device
                .cmd_draw_indexed(cb, idxs.len() as u32, 1, 0, 0, 0);
            ctx.device.cmd_end_render_pass(cb);
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_draw()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_draw()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    let read_bytes = (GFX_WIDTH() * GFX_HEIGHT() * 4) as u64;
    let stage_rb = ctx.alloc_host_buf(read_bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
    ctx.submit_sync(|cb| unsafe {
        let reg = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: GFX_WIDTH(),
                height: GFX_HEIGHT(),
                depth: 1,
            })];
        ctx.device.cmd_copy_image_to_buffer(
            cb,
            img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            stage_rb.buf,
            &reg,
        );
    })?;
    let pixels = ctx.read_host(&stage_rb, read_bytes as usize)?;
    let px = |x: u32, y: u32| -> [u8; 4] {
        let off = ((y * GFX_WIDTH() + x) * 4) as usize;
        [pixels[off], pixels[off + 1], pixels[off + 2], pixels[off + 3]]
    };
    let corner = px(4, 4);
    let center = px(GFX_WIDTH() / 2, GFX_HEIGHT() / 2);
    let near_eq = |a: [u8; 4], b: [u8; 4]| {
        a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| x.abs_diff(y) <= 2)
    };
    if !near_eq(corner, [16, 24, 32, 255]) {
        return Err(format!("W3 corner pixel mismatch: got={corner:?}"));
    }
    let exp_center = [col_r_byte, col_g_byte, col_b_byte, 255];
    if !near_eq(center, exp_center) {
        return Err(format!(
            "W3 center pixel mismatch: got={center:?} exp={exp_center:?}"
        ));
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    println!(
        "W3_GRAPHICS size={} tris={} cold_compile_us={:.1} warm_compile_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} corner={:?} center={:?} PASS",
        GFX_WIDTH(), GFX_TRIS(), cold_compile_us, warm_compile_us, gpu_med, gpu_p95, wall_med, wall_p95, corner, center
    );

    ctx.free_buf(stage_rb);
    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_framebuffer(fb, None);
        ctx.device.destroy_render_pass(rp, None);
        ctx.device.destroy_image_view(iv, None);
        ctx.device.destroy_image(img, None);
        ctx.device.free_memory(img_mem, None);
    }
    ctx.free_buf(vram_ib);
    ctx.free_buf(vram_vb);
    ctx.free_buf(stage_ib);
    ctx.free_buf(stage_vb);
    Ok(())
}

fn encode_vk_instance_masked(blas_va: u64, sbt_off: u32, mask: u8) -> [u8; 64] {
    let mut out = [0u8; 64];
    // 3x4 identity matrix
    out[0..4].copy_from_slice(&1.0f32.to_le_bytes());
    out[20..24].copy_from_slice(&1.0f32.to_le_bytes());
    out[40..44].copy_from_slice(&1.0f32.to_le_bytes());
    let custom_mask = (mask as u32) << 24;
    let sbt_flags = sbt_off & 0x00ff_ffff;
    out[48..52].copy_from_slice(&custom_mask.to_le_bytes());
    out[52..56].copy_from_slice(&sbt_flags.to_le_bytes());
    out[56..64].copy_from_slice(&blas_va.to_le_bytes());
    out
}

fn encode_vk_instance(blas_va: u64) -> [u8; 64] {
    encode_vk_instance_masked(blas_va, 0, 0xff)
}

fn encode_vk_instance_xform(blas_va: u64, sx: f32, sy: f32, tx: f32, ty: f32, custom: u32) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[0..4].copy_from_slice(&sx.to_le_bytes());
    out[12..16].copy_from_slice(&tx.to_le_bytes());
    out[20..24].copy_from_slice(&sy.to_le_bytes());
    out[28..32].copy_from_slice(&ty.to_le_bytes());
    out[40..44].copy_from_slice(&1.0f32.to_le_bytes());
    let custom_mask = (0xffu32 << 24) | (custom & 0x00ff_ffff);
    out[48..52].copy_from_slice(&custom_mask.to_le_bytes());
    out[56..64].copy_from_slice(&blas_va.to_le_bytes());
    out
}

fn run_rt_ray_query(
    ctx: &VkCtx,
    salt_x: f32,
    timed_runs: usize,
) -> Result<(), String> {
    run_rt_ray_query_sized(ctx, "W4_RT_RAY_QUERY", salt_x, RT_DIM, 4, 2, timed_runs, false)
}

struct RtGridScene {
    num_tris: usize,
    n_rays: usize,
    expected_hits: Vec<u32>,
    as_build_us: f64,
    v_stage: BufAlloc,
    v_vram: BufAlloc,
    blas_buf: BufAlloc,
    scratch_buf: BufAlloc,
    blas: vk::AccelerationStructureKHR,
    inst_stage: BufAlloc,
    inst_vram: BufAlloc,
    tlas_buf: BufAlloc,
    tlas_scratch: BufAlloc,
    tlas: vk::AccelerationStructureKHR,
    ray_stage: BufAlloc,
    ray_vram: BufAlloc,
    hit_vram: BufAlloc,
    hit_stage: BufAlloc,
}

impl RtGridScene {
    fn build(
        ctx: &VkCtx,
        salt_x: f32,
        rt_dim: u32,
        grid_rows: u32,
        grid_cols: u32,
    ) -> Result<Self, String> {
        let num_tris = (grid_rows * grid_cols * 2) as usize;
        let dx = 1.5f32 / (grid_cols as f32);
        let dy = 2.0f32 / (grid_rows as f32);
        let mut tris: Vec<f32> = Vec::with_capacity(num_tris * 9);
        for row in 0..grid_rows {
            for col in 0..grid_cols {
                let x0 = -1.0 + (col as f32) * dx + salt_x;
                let x1 = x0 + dx;
                let y0 = -1.0 + (row as f32) * dy;
                let y1 = y0 + dy;
                let z = -2.0;
                tris.extend_from_slice(&[x0, y0, z, x1, y0, z, x1, y1, z]);
                tris.extend_from_slice(&[x0, y0, z, x1, y1, z, x0, y1, z]);
            }
        }
        let tri_bytes: Vec<u8> = tris.iter().flat_map(|f| f.to_le_bytes()).collect();
        let v_stage = ctx.alloc_host_buf(tri_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&v_stage, &tri_bytes)?;
        let v_vram = ctx.alloc_vram_buf(
            tri_bytes.len() as u64,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&v_stage, &v_vram, tri_bytes.len() as u64)?;
        let vva = ctx.buffer_va(v_vram.buf);

        let as_build_t0 = Instant::now();
        let blas_geom = [vk::AccelerationStructureGeometryKHR {
            geometry_type: vk::GeometryTypeKHR::TRIANGLES,
            flags: vk::GeometryFlagsKHR::OPAQUE,
            geometry: vk::AccelerationStructureGeometryDataKHR {
                triangles: vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                    .vertex_format(vk::Format::R32G32B32_SFLOAT)
                    .vertex_data(vk::DeviceOrHostAddressConstKHR { device_address: vva })
                    .vertex_stride(12)
                    .max_vertex((num_tris * 3 - 1) as u32)
                    .index_type(vk::IndexType::NONE_KHR),
            },
            ..Default::default()
        }];
        let blas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
            .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&blas_geom);
        let mut blas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            ctx.accel_ext.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE,
                &blas_info,
                &[num_tris as u32],
                &mut blas_sizes,
            );
        }
        let blas_buf = ctx.alloc_vram_buf(
            blas_sizes.acceleration_structure_size,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let scratch_sz = blas_sizes.build_scratch_size.max(4096) + ctx.scratch_align;
        let scratch_buf = ctx.alloc_vram_buf(
            scratch_sz,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let scratch_va = (ctx.buffer_va(scratch_buf.buf) + ctx.scratch_align - 1) & !(ctx.scratch_align - 1);
        let blas = unsafe {
            ctx.accel_ext.create_acceleration_structure(
                &vk::AccelerationStructureCreateInfoKHR::default()
                    .buffer(blas_buf.buf)
                    .size(blas_sizes.acceleration_structure_size)
                    .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL),
                None,
            )
        }
        .map_err(|e| format!("create_as(BLAS): {e:?}"))?;
        let mut blas_cmd = blas_info;
        blas_cmd.dst_acceleration_structure = blas;
        blas_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
            device_address: scratch_va,
        };
        let blas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
            primitive_count: num_tris as u32,
            ..Default::default()
        }];
        ctx.submit_sync(|cb| unsafe {
            ctx.accel_ext
                .cmd_build_acceleration_structures(cb, &[blas_cmd], &[&blas_ranges[..]]);
        })?;
        let blas_va = unsafe {
            ctx.accel_ext.get_acceleration_structure_device_address(
                &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                    .acceleration_structure(blas),
            )
        };

        let inst_bytes = encode_vk_instance(blas_va);
        let inst_stage = ctx.alloc_host_buf(256, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&inst_stage, &inst_bytes)?;
        let inst_vram = ctx.alloc_vram_buf(
            256,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&inst_stage, &inst_vram, 64)?;
        let iva = ctx.buffer_va(inst_vram.buf);
        let tlas_geom = [vk::AccelerationStructureGeometryKHR {
            geometry_type: vk::GeometryTypeKHR::INSTANCES,
            geometry: vk::AccelerationStructureGeometryDataKHR {
                instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                    .array_of_pointers(false)
                    .data(vk::DeviceOrHostAddressConstKHR { device_address: iva }),
            },
            ..Default::default()
        }];
        let tlas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&tlas_geom);
        let mut tlas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            ctx.accel_ext.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE,
                &tlas_info,
                &[1u32],
                &mut tlas_sizes,
            );
        }
        let tlas_buf = ctx.alloc_vram_buf(
            tlas_sizes.acceleration_structure_size,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let tlas_scratch = ctx.alloc_vram_buf(
            tlas_sizes.build_scratch_size.max(4096) + ctx.scratch_align,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let tlas_scratch_va =
            (ctx.buffer_va(tlas_scratch.buf) + ctx.scratch_align - 1) & !(ctx.scratch_align - 1);
        let tlas = unsafe {
            ctx.accel_ext.create_acceleration_structure(
                &vk::AccelerationStructureCreateInfoKHR::default()
                    .buffer(tlas_buf.buf)
                    .size(tlas_sizes.acceleration_structure_size)
                    .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL),
                None,
            )
        }
        .map_err(|e| format!("create_as(TLAS): {e:?}"))?;
        let mut tlas_cmd = tlas_info;
        tlas_cmd.dst_acceleration_structure = tlas;
        tlas_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
            device_address: tlas_scratch_va,
        };
        let tlas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
            primitive_count: 1,
            ..Default::default()
        }];
        ctx.submit_sync(|cb| unsafe {
            ctx.accel_ext
                .cmd_build_acceleration_structures(cb, &[tlas_cmd], &[&tlas_ranges[..]]);
        })?;
        let as_build_us = as_build_t0.elapsed().as_secs_f64() * 1_000_000.0;

        let n_rays = (rt_dim * rt_dim) as usize;
        let mut ray_bytes = Vec::with_capacity(n_rays * 16);
        let mut expected_hits = Vec::with_capacity(n_rays);
        for gy in 0..rt_dim {
            for gx in 0..rt_dim {
                let rx = -0.95 + (gx as f32 + 0.5) * (1.90 / rt_dim as f32) + salt_x;
                let ry = -0.95 + (gy as f32 + 0.5) * (1.90 / rt_dim as f32);
                let rz = 0.0f32;
                for f in [rx, ry, rz, 0.0f32] {
                    ray_bytes.extend_from_slice(&f.to_le_bytes());
                }
                let hit = (rx >= (-1.0 + salt_x + 1e-4))
                    && (rx <= (0.5 + salt_x - 1e-4))
                    && (ry >= -1.0 + 1e-4)
                    && (ry <= 1.0 - 1e-4);
                expected_hits.push(if hit { 1u32 } else { 0u32 });
            }
        }

        let ray_stage = ctx.alloc_host_buf((n_rays * 16) as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&ray_stage, &ray_bytes)?;
        let ray_vram = ctx.alloc_vram_buf(
            (n_rays * 16) as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&ray_stage, &ray_vram, (n_rays * 16) as u64)?;

        let hit_vram = ctx.alloc_vram_buf(
            (n_rays * 4) as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        let hit_stage = ctx.alloc_host_buf((n_rays * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST)?;

        Ok(Self {
            num_tris,
            n_rays,
            expected_hits,
            as_build_us,
            v_stage,
            v_vram,
            blas_buf,
            scratch_buf,
            blas,
            inst_stage,
            inst_vram,
            tlas_buf,
            tlas_scratch,
            tlas,
            ray_stage,
            ray_vram,
            hit_vram,
            hit_stage,
        })
    }

    fn verify_hits(&self, ctx: &VkCtx, label: &str) -> Result<(usize, usize), String> {
        ctx.copy_buf_sync(&self.hit_vram, &self.hit_stage, (self.n_rays * 4) as u64)?;
        let hit_bytes = ctx.read_host(&self.hit_stage, self.n_rays * 4)?;
        let mut got_hits = 0usize;
        let mut exp_hits = 0usize;
        for (i, c) in hit_bytes.chunks_exact(4).enumerate() {
            let v = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            if v != 0 {
                got_hits += 1;
            }
            if self.expected_hits[i] != 0 {
                exp_hits += 1;
            }
            if v != self.expected_hits[i] {
                return Err(format!(
                    "{label} RT mismatch at ray {i}: got={v} exp={}",
                    self.expected_hits[i]
                ));
            }
        }
        Ok((got_hits, exp_hits))
    }

    fn free(self, ctx: &VkCtx) {
        unsafe {
            ctx.accel_ext.destroy_acceleration_structure(self.tlas, None);
            ctx.accel_ext.destroy_acceleration_structure(self.blas, None);
        }
        ctx.free_buf(self.hit_stage);
        ctx.free_buf(self.hit_vram);
        ctx.free_buf(self.ray_vram);
        ctx.free_buf(self.ray_stage);
        ctx.free_buf(self.tlas_scratch);
        ctx.free_buf(self.tlas_buf);
        ctx.free_buf(self.inst_vram);
        ctx.free_buf(self.inst_stage);
        ctx.free_buf(self.scratch_buf);
        ctx.free_buf(self.blas_buf);
        ctx.free_buf(self.v_vram);
        ctx.free_buf(self.v_stage);
    }
}

fn run_rt_ray_query_sized(
    ctx: &VkCtx,
    label: &str,
    salt_x: f32,
    rt_dim: u32,
    grid_rows: u32,
    grid_cols: u32,
    timed_runs: usize,
    print_tri_count: bool,
) -> Result<(), String> {
    if !ctx.has_rt {
        println!("{label} SKIPPED (--skip-rt or RT extensions unavailable)");
        return Ok(());
    }

    let scene = RtGridScene::build(ctx, salt_x, rt_dim, grid_rows, grid_cols)?;
    let n_rays = scene.n_rays;
    let num_tris = scene.num_tris;
    let as_build_us = scene.as_build_us;

    let cold_t0 = Instant::now();
    let cs = ctx.create_shader(&spv_ray_query_comp())?;
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("create_dsl(rt): {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("create_pl(rt): {e:?}"))?;
    let pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("create_pipe(rt): {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("create_pipe(rt warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::ACCELERATION_STRUCTURE_KHR,
                        descriptor_count: 1,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 2,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("create_dpool(rt): {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("alloc_dset(rt): {e:?}"))?[0];

    let tlas_arr = [scene.tlas];
    let mut as_write = vk::WriteDescriptorSetAccelerationStructureKHR::default()
        .acceleration_structures(&tlas_arr);
    let mut w_as = vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .push_next(&mut as_write);
    w_as.descriptor_count = 1;
    let ray_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.ray_vram.buf)
        .range((n_rays * 16) as u64)];
    let hit_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.hit_vram.buf)
        .range((n_rays * 4) as u64)];
    let writes = [
        w_as,
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&ray_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&hit_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("create_qp(rt): {e:?}"))?;

    let groups = (n_rays as u32) / COMPUTE_WORKGROUP_SIZE;
    let run_rt = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[dset], &[]);
            ctx.device.cmd_dispatch(cb, groups, 1, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_rt()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_rt()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    let (got_hits, exp_hits) = scene.verify_hits(ctx, "W4")?;

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let mrays_per_s = (n_rays as f64) / gpu_med;
    if print_tri_count {
        println!(
            "{} rays={} tris={} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} hits={}/{} mrays_s={:.2} PASS",
            label, n_rays, num_tris, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, got_hits, exp_hits, mrays_per_s
        );
    } else {
        println!(
            "{} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} hits={}/{} mrays_s={:.2} PASS",
            label, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, got_hits, exp_hits, mrays_per_s
        );
    }

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs, None);
    }
    scene.free(ctx);
    Ok(())
}

// ── Wave 18 Broadened Workloads (W6..W8) ─────────────────────────────────────────

fn spv_vram_triad_comp() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3u = b.type_vector(u32_t, 3);

    let rarr = b.type_runtime_array(f32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rarr]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_t);

    let v_a = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_a, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_a, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let v_b = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_b, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_b, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let v_out = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c_row_stride = b.constant_bit32(u32_t, 4096 * COMPUTE_WORKGROUP_SIZE);
    let c_two = b.constant_bit32(f32_t, 2.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let gy = b.composite_extract(u32_t, None, gid, [1]).unwrap();
    let row_off = b.i_mul(u32_t, None, gy, c_row_stride).unwrap();
    let idx = b.i_add(u32_t, None, row_off, gx).unwrap();

    let pa = b.access_chain(p_f32, None, v_a, [c0, idx]).unwrap();
    let pb = b.access_chain(p_f32, None, v_b, [c0, idx]).unwrap();
    let a = b.load(f32_t, None, pa, None, []).unwrap();
    let bv = b.load(f32_t, None, pb, None, []).unwrap();
    let scaled = b.f_mul(f32_t, None, a, c_two).unwrap();
    let sum = b.f_add(f32_t, None, scaled, bv).unwrap();
    let po = b.access_chain(p_f32, None, v_out, [c0, idx]).unwrap();
    b.store(po, sum, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_a, v_b, v_out, v_gid]);
    b.execution_mode(
        m,
        rspirv::spirv::ExecutionMode::LocalSize,
        [COMPUTE_WORKGROUP_SIZE, 1, 1],
    );
    assemble(b)
}

fn spv_w7_quad_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let pc_st = b.type_struct([v4f]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_pc_st = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let p_pc_v4f = b.type_pointer(None, StorageClass::PushConstant, v4f);
    let v_pc = b.variable(p_pc_st, None, StorageClass::PushConstant, None);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out2 = b.type_pointer(None, StorageClass::Output, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_pos = b.variable(p_in2, None, StorageClass::Input, None);
    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_uv = b.variable(p_out2, None, StorageClass::Output, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);

    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf_half = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf_075 = b.constant_bit32(f32_t, 0.75f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p2 = b.load(v2f, None, in_pos, None, []).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let pc_ptr = b.access_chain(p_pc_v4f, None, v_pc, [c0]).unwrap();
    let pc = b.load(v4f, None, pc_ptr, None, []).unwrap();

    let px = b.composite_extract(f32_t, None, p2, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p2, [1]).unwrap();
    let dx = b.composite_extract(f32_t, None, pc, [0]).unwrap();
    let dy = b.composite_extract(f32_t, None, pc, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, pc, [2]).unwrap();
    let tint = b.composite_extract(f32_t, None, pc, [3]).unwrap();

    let ox = b.f_add(f32_t, None, px, dx).unwrap();
    let oy = b.f_add(f32_t, None, py, dy).unwrap();
    let pos4 = b.composite_construct(v4f, None, [ox, oy, pz, cf1]).unwrap();
    let tg = b.f_mul(f32_t, None, tint, cf_half).unwrap();
    let col = b.composite_construct(v4f, None, [tint, tg, cf_075, cf1]).unwrap();

    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [v_pc, in_pos, in_uv, out_pos, out_uv, out_col],
    );
    assemble(b)
}

fn spv_w12_indirect_quad_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let rt_arr = b.type_runtime_array(v4f);
    b.decorate(rt_arr, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let ssbo_st = b.type_struct([rt_arr]);
    b.decorate(ssbo_st, Decoration::BufferBlock, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo_st = b.type_pointer(None, StorageClass::Uniform, ssbo_st);
    let p_ssbo_v4f = b.type_pointer(None, StorageClass::Uniform, v4f);
    let v_ssbo = b.variable(p_ssbo_st, None, StorageClass::Uniform, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_in_u32 = b.type_pointer(None, StorageClass::Input, u32_t);
    let p_out2 = b.type_pointer(None, StorageClass::Output, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_pos = b.variable(p_in2, None, StorageClass::Input, None);
    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let in_inst = b.variable(p_in_u32, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_uv = b.variable(p_out2, None, StorageClass::Output, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);

    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(in_inst, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf_half = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf_075 = b.constant_bit32(f32_t, 0.75f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p2 = b.load(v2f, None, in_pos, None, []).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let inst_idx = b.load(u32_t, None, in_inst, None, []).unwrap();
    let ssbo_ptr = b.access_chain(p_ssbo_v4f, None, v_ssbo, [c0, inst_idx]).unwrap();
    let pc = b.load(v4f, None, ssbo_ptr, None, []).unwrap();

    let px = b.composite_extract(f32_t, None, p2, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p2, [1]).unwrap();
    let dx = b.composite_extract(f32_t, None, pc, [0]).unwrap();
    let dy = b.composite_extract(f32_t, None, pc, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, pc, [2]).unwrap();
    let tint = b.composite_extract(f32_t, None, pc, [3]).unwrap();

    let ox = b.f_add(f32_t, None, px, dx).unwrap();
    let oy = b.f_add(f32_t, None, py, dy).unwrap();
    let pos4 = b.composite_construct(v4f, None, [ox, oy, pz, cf1]).unwrap();
    let tg = b.f_mul(f32_t, None, tint, cf_half).unwrap();
    let col = b.composite_construct(v4f, None, [tint, tg, cf_075, cf1]).unwrap();

    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [v_ssbo, in_pos, in_uv, in_inst, out_pos, out_uv, out_col],
    );
    assemble(b)
}

fn spv_w7_tex_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let img_t = b.type_image(
        f32_t,
        rspirv::spirv::Dim::Dim2D,
        0,
        0,
        0,
        1,
        rspirv::spirv::ImageFormat::Unknown,
        None,
    );
    let simg_t = b.type_sampled_image(img_t);
    let p_simg = b.type_pointer(None, StorageClass::UniformConstant, simg_t);
    let v_tex = b.variable(p_simg, None, StorageClass::UniformConstant, None);
    b.decorate(v_tex, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_tex, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_in4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let in_col = b.variable(p_in4, None, StorageClass::Input, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let simg = b.load(simg_t, None, v_tex, None, []).unwrap();
    let texel = b
        .image_sample_explicit_lod(
            v4f,
            None,
            simg,
            uv,
            rspirv::spirv::ImageOperands::LOD,
            [Operand::IdRef(cf0)],
        )
        .unwrap();
    let out = b.f_mul(v4f, None, texel, col).unwrap();
    b.store(out_col, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [v_tex, in_uv, in_col, out_col],
    );
    b.execution_mode(
        m,
        rspirv::spirv::ExecutionMode::OriginUpperLeft,
        [],
    );
    assemble(b)
}

fn run_vram_bw(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    let byte_len = (VRAM_BW_ELEMS * 4) as u64;
    let stage = ctx.alloc_host_buf(
        byte_len,
        vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_a = ctx.alloc_vram_buf(
        byte_len,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_b = ctx.alloc_vram_buf(
        byte_len,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_out = ctx.alloc_vram_buf(
        byte_len,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
    )?;

    let mut a_bytes = vec![0u8; byte_len as usize];
    let mut b_bytes = vec![0u8; byte_len as usize];
    for i in 0..VRAM_BW_ELEMS {
        let va = 1.0f32 + ((i % 251) as f32) * 0.01;
        let vb = 0.5f32 + ((i % 199) as f32) * 0.02;
        a_bytes[i * 4..i * 4 + 4].copy_from_slice(&va.to_le_bytes());
        b_bytes[i * 4..i * 4 + 4].copy_from_slice(&vb.to_le_bytes());
    }
    ctx.write_host(&stage, &a_bytes)?;
    ctx.copy_buf_sync(&stage, &vram_a, byte_len)?;
    drop(a_bytes);
    ctx.write_host(&stage, &b_bytes)?;
    ctx.copy_buf_sync(&stage, &vram_b, byte_len)?;
    drop(b_bytes);

    let cs = ctx.create_shader(&spv_vram_triad_comp())?;
    let bindings = [0u32, 1, 2]
        .iter()
        .map(|&b| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(b)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        })
        .collect::<Vec<_>>();
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("W6 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("W6 create_pl: {e:?}"))?;
    let cpi = vk::ComputePipelineCreateInfo::default()
        .stage(
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(cs)
                .name(c"main"),
        )
        .layout(pl);
    let pipe = unsafe {
        ctx.device
            .create_compute_pipelines(vk::PipelineCache::null(), &[cpi], None)
    }
    .map_err(|(_, e)| format!("W6 create_compute_pipelines: {e:?}"))?[0];

    let pool_sizes = [vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_BUFFER,
        descriptor_count: 3,
    }];
    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&pool_sizes),
            None,
        )
    }
    .map_err(|e| format!("W6 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W6 alloc_dset: {e:?}"))?[0];
    let bi_a = [vk::DescriptorBufferInfo::default().buffer(vram_a.buf).range(byte_len)];
    let bi_b = [vk::DescriptorBufferInfo::default().buffer(vram_b.buf).range(byte_len)];
    let bi_out = [vk::DescriptorBufferInfo::default().buffer(vram_out.buf).range(byte_len)];
    let writes = [
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&bi_a),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&bi_b),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&bi_out),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W6 create_qp: {e:?}"))?;

    let gx = 4096u32;
    let gy = ((VRAM_BW_ELEMS as u32) / COMPUTE_WORKGROUP_SIZE) / gx;
    let run_once = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[dset], &[]);
            ctx.device.cmd_dispatch(cb, gx, gy, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..3.min(timed_runs) {
        let _ = run_once()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_once()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    ctx.copy_buf_sync(&vram_out, &stage, byte_len)?;
    let got_bytes = ctx.read_host(&stage, byte_len as usize)?;
    let mut max_err = 0.0f32;
    for (i, chunk) in got_bytes.chunks_exact(4).enumerate() {
        let got = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let va = 1.0f32 + ((i % 251) as f32) * 0.01;
        let vb = 0.5f32 + ((i % 199) as f32) * 0.02;
        let exp = va * 2.0f32 + vb;
        let err = (got - exp).abs();
        if err > max_err {
            max_err = err;
        }
        if !got.is_finite() || err > 1e-4 {
            return Err(format!("W6 mismatch at idx={i}: got={got} exp={exp} err={err}"));
        }
    }

    let bytes_per_dispatch = byte_len * 3;
    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let gb_s = (bytes_per_dispatch as f64) / (gpu_med * 1000.0);
    println!(
        "W6_VRAM_BW bytes_per_dispatch={} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} gb_s={:.2} max_err={:.6} PASS",
        bytes_per_dispatch, gpu_med, gpu_p95, wall_med, wall_p95, gb_s, max_err
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs, None);
    }
    ctx.free_buf(vram_out);
    ctx.free_buf(vram_b);
    ctx.free_buf(vram_a);
    ctx.free_buf(stage);
    Ok(())
}

fn run_multi_draw_1080p(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    run_multi_draw_1080p_inner(ctx, timed_runs, false)
}

fn run_indirect_draw_1080p(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    run_multi_draw_1080p_inner(ctx, timed_runs, true)
}

fn run_multi_draw_1080p_inner(
    ctx: &VkCtx,
    timed_runs: usize,
    indirect: bool,
) -> Result<(), String> {
    let label = if indirect {
        "W12_INDIRECT_DRAW_1080P"
    } else {
        "W7_MULTI_DRAW_1080P"
    };
    let trace = std::env::var_os("W7_TRACE").is_some();
    if trace {
        eprintln!("W7_TRACE: alloc buffers/textures");
    }
    // Unit centered quad [-0.35, 0.35]^2 with UVs [0, 1]^2
    let verts: [[f32; 4]; 4] = [
        [-0.35, -0.35, 0.0, 0.0],
        [0.35, -0.35, 1.0, 0.0],
        [0.35, 0.35, 1.0, 1.0],
        [-0.35, 0.35, 0.0, 1.0],
    ];
    let idxs: [u32; 6] = [0, 1, 2, 0, 2, 3];
    let vbytes: Vec<u8> = verts.iter().flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes())).collect();
    let ibytes: Vec<u8> = idxs.iter().flat_map(|i| i.to_le_bytes()).collect();

    let stage_vb = ctx.alloc_host_buf(vbytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    let stage_ib = ctx.alloc_host_buf(ibytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&stage_vb, &vbytes)?;
    ctx.write_host(&stage_ib, &ibytes)?;
    let vram_vb = ctx.alloc_vram_buf(
        vbytes.len() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_ib = ctx.alloc_vram_buf(
        ibytes.len() as u64,
        vk::BufferUsageFlags::INDEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&stage_vb, &vram_vb, vbytes.len() as u64)?;
    ctx.copy_buf_sync(&stage_ib, &vram_ib, ibytes.len() as u64)?;

    // 256x256 sampled texture with solid [200, 120, 60, 255] inside [64..192)^2
    const TEX_DIM: u32 = 256;
    let tex_bytes_len = (TEX_DIM * TEX_DIM * 4) as u64;
    let mut tex_pixels = Vec::with_capacity(tex_bytes_len as usize);
    for y in 0..TEX_DIM {
        for x in 0..TEX_DIM {
            if (64..192).contains(&x) && (64..192).contains(&y) {
                tex_pixels.extend_from_slice(&[200, 120, 60, 255]);
            } else {
                let c = if ((x / 16) + (y / 16)) % 2 == 0 { 40 } else { 180 };
                tex_pixels.extend_from_slice(&[c, 80, 140, 255]);
            }
        }
    }
    let stage_tex = ctx.alloc_host_buf(tex_bytes_len, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&stage_tex, &tex_pixels)?;

    let alloc_vram_img = |format: vk::Format,
                          width: u32,
                          height: u32,
                          usage: vk::ImageUsageFlags,
                          aspect: vk::ImageAspectFlags|
     -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView), String> {
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let im = unsafe { ctx.device.create_image(&ici, None) }
            .map_err(|e| format!("W7 create_image: {e:?}"))?;
        let req = unsafe { ctx.device.get_image_memory_requirements(im) };
        let mem_idx = find_mem_type(
            &ctx.mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        )
        .ok_or("W7 no DEVICE_LOCAL memory type for image")?;
        let mem = unsafe {
            ctx.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            )
        }
        .map_err(|e| format!("W7 allocate_memory(img): {e:?}"))?;
        unsafe { ctx.device.bind_image_memory(im, mem, 0) }
            .map_err(|e| format!("W7 bind_image_memory: {e:?}"))?;
        let iv = unsafe {
            ctx.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(im)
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
        }
        .map_err(|e| format!("W7 create_image_view: {e:?}"))?;
        Ok((im, mem, iv))
    };

    let (tex_img, tex_mem, tex_iv) = alloc_vram_img(
        vk::Format::R8G8B8A8_UNORM,
        TEX_DIM,
        TEX_DIM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageAspectFlags::COLOR,
    )?;
    ctx.submit_sync(|cb| unsafe {
        let subr = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let to_dst = [vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(tex_img)
            .subresource_range(subr)];
        ctx.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &to_dst,
        );
        let reg = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: TEX_DIM,
                height: TEX_DIM,
                depth: 1,
            })];
        ctx.device.cmd_copy_buffer_to_image(
            cb,
            stage_tex.buf,
            tex_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &reg,
        );
        let to_ro = [vk::ImageMemoryBarrier::default()
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(tex_img)
            .subresource_range(subr)];
        ctx.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &to_ro,
        );
    })?;

    if trace {
        eprintln!("W7_TRACE: upload tex done, creating rp/fb");
    }
    let sampler = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .max_lod(0.0),
            None,
        )
    }
    .map_err(|e| format!("W7 create_sampler: {e:?}"))?;

    let (col_img, col_mem, col_iv) = alloc_vram_img(
        vk::Format::R8G8B8A8_UNORM,
        W7_WIDTH,
        W7_HEIGHT,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (dep_img, dep_mem, dep_iv) = alloc_vram_img(
        vk::Format::D32_SFLOAT,
        W7_WIDTH,
        W7_HEIGHT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageAspectFlags::DEPTH,
    )?;

    let atts = [
        vk::AttachmentDescription::default()
            .format(vk::Format::R8G8B8A8_UNORM)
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
    let col_ref = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let dep_ref = vk::AttachmentReference::default()
        .attachment(1)
        .layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
    let subpass = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&col_ref)
        .depth_stencil_attachment(&dep_ref)];
    let rp = unsafe {
        ctx.device.create_render_pass(
            &vk::RenderPassCreateInfo::default()
                .attachments(&atts)
                .subpasses(&subpass),
            None,
        )
    }
    .map_err(|e| format!("W7 create_render_pass: {e:?}"))?;
    let fb = unsafe {
        ctx.device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(rp)
                .attachments(&[col_iv, dep_iv])
                .width(W7_WIDTH)
                .height(W7_HEIGHT)
                .layers(1),
            None,
        )
    }
    .map_err(|e| format!("W7 create_framebuffer: {e:?}"))?;

    if trace {
        eprintln!("W7_TRACE: shaders");
    }
    let vs = ctx.create_shader(&if indirect {
        spv_w12_indirect_quad_vs()
    } else {
        spv_w7_quad_vs()
    })?;
    let fs = ctx.create_shader(&spv_w7_tex_fs())?;
    let mut dsl_bindings = vec![vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    if indirect {
        dsl_bindings.push(
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX),
        );
    }
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&dsl_bindings),
            None,
        )
    }
    .map_err(|e| format!("W7 create_dsl: {e:?}"))?;
    let pc_range = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX)
        .offset(0)
        .size(16)];
    let pl_ci = vk::PipelineLayoutCreateInfo::default().set_layouts(std::slice::from_ref(&dsl));
    let pl_ci = if indirect {
        pl_ci
    } else {
        pl_ci.push_constant_ranges(&pc_range)
    };
    let pl = unsafe { ctx.device.create_pipeline_layout(&pl_ci, None) }
        .map_err(|e| format!("W7 create_pl: {e:?}"))?;

    let mut dpool_sizes = vec![vk::DescriptorPoolSize {
        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
        descriptor_count: 1,
    }];
    if indirect {
        dpool_sizes.push(vk::DescriptorPoolSize {
            ty: vk::DescriptorType::STORAGE_BUFFER,
            descriptor_count: 1,
        });
    }
    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&dpool_sizes),
            None,
        )
    }
    .map_err(|e| format!("W7 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W7 alloc_dset: {e:?}"))?[0];
    let img_info = [vk::DescriptorImageInfo::default()
        .sampler(sampler)
        .image_view(tex_iv)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let dw = [vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .image_info(&img_info)];
    unsafe { ctx.device.update_descriptor_sets(&dw, &[]) };

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let v_bind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(16)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let v_attr = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(8),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&v_bind)
        .vertex_attribute_descriptions(&v_attr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS);
    let cb_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cb_att);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let gpi = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb_st)
        .dynamic_state(&dyn_st)
        .layout(pl)
        .render_pass(rp)
        .subpass(0);
    if trace {
        eprintln!("W7_TRACE: pipeline");
    }
    let pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpi], None)
    }
    .map_err(|(_, e)| format!("W7 create_graphics_pipelines: {e:?}"))?[0];

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W7 create_qp: {e:?}"))?;

    let mut draw_pcs: Vec<[u8; 16]> = Vec::with_capacity(W7_DRAWS);
    for d in 0..W7_DRAWS {
        let (dx, dy, z, tint) = if d == 32 {
            (0.0f32, 0.0f32, 0.15f32, 1.0f32)
        } else if d < 32 {
            let fx = (((d % 8) as f32) / 7.0 - 0.5) * 0.8;
            let fy = (((d / 8) as f32) / 3.0 - 0.5) * 0.8;
            (fx, fy, 0.85 - (d as f32) * 0.015, 0.5)
        } else {
            (0.0f32, 0.0f32, 0.25 + ((d - 33) as f32) * 0.015, 0.4)
        };
        let mut pc = [0u8; 16];
        pc[0..4].copy_from_slice(&dx.to_le_bytes());
        pc[4..8].copy_from_slice(&dy.to_le_bytes());
        pc[8..12].copy_from_slice(&z.to_le_bytes());
        pc[12..16].copy_from_slice(&tint.to_le_bytes());
        draw_pcs.push(pc);
    }

    let indirect_bufs = if indirect {
        let ssbo_bytes: Vec<u8> = draw_pcs.iter().flat_map(|pc| pc.iter().copied()).collect();
        let stage_ssbo =
            ctx.alloc_host_buf(ssbo_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&stage_ssbo, &ssbo_bytes)?;
        let vram_ssbo = ctx.alloc_vram_buf(
            ssbo_bytes.len() as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&stage_ssbo, &vram_ssbo, ssbo_bytes.len() as u64)?;

        let ind_bytes: Vec<u8> = (0..W7_DRAWS as u32)
            .flat_map(|d| {
                [
                    6u32.to_le_bytes(),
                    1u32.to_le_bytes(),
                    0u32.to_le_bytes(),
                    0u32.to_le_bytes(),
                    d.to_le_bytes(),
                ]
                .into_iter()
                .flatten()
            })
            .collect();
        let stage_ind =
            ctx.alloc_host_buf(ind_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&stage_ind, &ind_bytes)?;
        let vram_ind = ctx.alloc_vram_buf(
            ind_bytes.len() as u64,
            vk::BufferUsageFlags::INDIRECT_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&stage_ind, &vram_ind, ind_bytes.len() as u64)?;

        let ssbo_info = [vk::DescriptorBufferInfo::default()
            .buffer(vram_ssbo.buf)
            .offset(0)
            .range(ssbo_bytes.len() as u64)];
        let dw_ssbo = [vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&ssbo_info)];
        unsafe { ctx.device.update_descriptor_sets(&dw_ssbo, &[]) };

        Some((stage_ssbo, vram_ssbo, stage_ind, vram_ind))
    } else {
        None
    };

    let clears = [
        vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [16.0 / 255.0, 24.0 / 255.0, 32.0 / 255.0, 1.0],
            },
        },
        vk::ClearValue {
            depth_stencil: vk::ClearDepthStencilValue {
                depth: 1.0,
                stencil: 0,
            },
        },
    ];
    let vp = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: W7_WIDTH as f32,
        height: W7_HEIGHT as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D {
            width: W7_WIDTH,
            height: W7_HEIGHT,
        },
    }];

    let run_draw = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            let rpb = vk::RenderPassBeginInfo::default()
                .render_pass(rp)
                .framebuffer(fb)
                .render_area(sc[0])
                .clear_values(&clears);
            ctx.device
                .cmd_begin_render_pass(cb, &rpb, vk::SubpassContents::INLINE);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::GRAPHICS,
                pl,
                0,
                &[dset],
                &[],
            );
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device
                .cmd_bind_vertex_buffers(cb, 0, &[vram_vb.buf], &[0]);
            ctx.device
                .cmd_bind_index_buffer(cb, vram_ib.buf, 0, vk::IndexType::UINT32);
            if let Some((_, _, _, ref vram_ind)) = indirect_bufs {
                ctx.device.cmd_draw_indexed_indirect(
                    cb,
                    vram_ind.buf,
                    0,
                    W7_DRAWS as u32,
                    20,
                );
            } else {
                for pc in &draw_pcs {
                    ctx.device
                        .cmd_push_constants(cb, pl, vk::ShaderStageFlags::VERTEX, 0, pc);
                    ctx.device.cmd_draw_indexed(cb, 6, 1, 0, 0, 0);
                }
            }
            ctx.device.cmd_end_render_pass(cb);
        })
    };

    if trace {
        eprintln!("W7_TRACE: draw");
    }
    for _ in 0..5.min(timed_runs) {
        let _ = run_draw()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_draw()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    if trace {
        eprintln!("W7_TRACE: readback");
    }

    let read_bytes = (W7_WIDTH * W7_HEIGHT * 4) as u64;
    let stage_rb = ctx.alloc_host_buf(read_bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
    ctx.submit_sync(|cb| unsafe {
        let reg = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: W7_WIDTH,
                height: W7_HEIGHT,
                depth: 1,
            })];
        ctx.device.cmd_copy_image_to_buffer(
            cb,
            col_img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            stage_rb.buf,
            &reg,
        );
    })?;
    let pixels = ctx.read_host(&stage_rb, read_bytes as usize)?;
    let px = |x: u32, y: u32| -> [u8; 4] {
        let off = ((y * W7_WIDTH + x) * 4) as usize;
        [pixels[off], pixels[off + 1], pixels[off + 2], pixels[off + 3]]
    };
    let corner = px(4, 4);
    let center = px(W7_WIDTH / 2, W7_HEIGHT / 2);
    let near_eq = |a: [u8; 4], b: [u8; 4]| {
        a.iter()
            .zip(b.iter())
            .all(|(&x, &y)| x.abs_diff(y) <= 2)
    };
    if !near_eq(corner, [16, 24, 32, 255]) {
        return Err(format!("W7 corner pixel mismatch: got={corner:?}"));
    }
    // Draw 32: texel [200, 120, 60, 255] * [1.0, 0.5, 0.75, 1.0] = [200, 60, 45, 255]
    let exp_center = [200, 60, 45, 255];
    if !near_eq(center, exp_center) {
        return Err(format!(
            "W7 center pixel mismatch (depth/texture/push-const check): got={center:?} exp={exp_center:?}"
        ));
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let fps_gpu = 1_000_000.0 / gpu_med;
    println!(
        "{} res={}x{} draws={} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} fps_gpu={:.1} corner={:?} center={:?} PASS",
        label, W7_WIDTH, W7_HEIGHT, W7_DRAWS, gpu_med, gpu_p95, wall_med, wall_p95, fps_gpu, corner, center
    );

    if let Some((stage_ssbo, vram_ssbo, stage_ind, vram_ind)) = indirect_bufs {
        ctx.free_buf(vram_ind);
        ctx.free_buf(stage_ind);
        ctx.free_buf(vram_ssbo);
        ctx.free_buf(stage_ssbo);
    }

    ctx.free_buf(stage_rb);
    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_framebuffer(fb, None);
        ctx.device.destroy_render_pass(rp, None);
        ctx.device.destroy_image_view(dep_iv, None);
        ctx.device.destroy_image(dep_img, None);
        ctx.device.free_memory(dep_mem, None);
        ctx.device.destroy_image_view(col_iv, None);
        ctx.device.destroy_image(col_img, None);
        ctx.device.free_memory(col_mem, None);
        ctx.device.destroy_sampler(sampler, None);
        ctx.device.destroy_image_view(tex_iv, None);
        ctx.device.destroy_image(tex_img, None);
        ctx.device.free_memory(tex_mem, None);
    }
    ctx.free_buf(stage_tex);
    ctx.free_buf(vram_ib);
    ctx.free_buf(vram_vb);
    ctx.free_buf(stage_ib);
    ctx.free_buf(stage_vb);
    Ok(())
}

fn run_rt_heavy(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    run_rt_ray_query_sized(
        ctx,
        "W8_RT_HEAVY",
        0.0,
        RT_HEAVY_DIM,
        16,
        16,
        timed_runs,
        true,
    )
}

fn run_rt_pipeline(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    let Some(rt_ext) = ctx.rt_pipe_ext.as_ref() else {
        println!("W9_RT_PIPELINE SKIPPED (--skip-rt or VK_KHR_ray_tracing_pipeline unavailable)");
        return Ok(());
    };

    let scene = RtGridScene::build(ctx, 0.0, RT_HEAVY_DIM, 16, 16)?;
    let n_rays = scene.n_rays;
    let num_tris = scene.num_tris;
    let as_build_us = scene.as_build_us;

    let cold_t0 = Instant::now();
    let rg_mod = ctx.create_shader(&spv_w9_raygen())?;
    let ms_mod = ctx.create_shader(&spv_w9_miss())?;
    let ch_mod = ctx.create_shader(&spv_w9_closest_hit())?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("W9 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("W9 create_pl: {e:?}"))?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(rg_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch_mod)
            .name(c"main"),
    ];
    let groups = [
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(1)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(2)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
    ];
    let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
        .stages(&stages)
        .groups(&groups)
        .max_pipeline_ray_recursion_depth(1)
        .layout(pl);
    let pipe = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W9 create_rt_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W9 create_rt_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let handle_size = ctx.sbt_handle_size as usize;
    let handle_align = (ctx.sbt_handle_align as usize).max(1);
    let base_align = (ctx.sbt_base_align as usize).max(handle_align).max(64);
    let stride = (handle_size + handle_align - 1) & !(handle_align - 1);
    let sbt_len = base_align * 3;
    let handles = unsafe { rt_ext.get_ray_tracing_shader_group_handles(pipe, 0, 3, 3 * handle_size) }
        .map_err(|e| format!("W9 get_rt_handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; sbt_len];
    sbt_bytes[0..handle_size].copy_from_slice(&handles[0..handle_size]);
    sbt_bytes[base_align..base_align + handle_size]
        .copy_from_slice(&handles[handle_size..2 * handle_size]);
    sbt_bytes[2 * base_align..2 * base_align + handle_size]
        .copy_from_slice(&handles[2 * handle_size..3 * handle_size]);

    let sbt_buf = ctx.alloc_host_buf(
        sbt_len as u64,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.write_host(&sbt_buf, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_buf.buf);

    let rg_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va,
        stride: stride as u64,
        size: stride as u64,
    };
    let ms_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + base_align as u64,
        stride: stride as u64,
        size: stride as u64,
    };
    let ht_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + (2 * base_align) as u64,
        stride: stride as u64,
        size: stride as u64,
    };
    let call_reg = vk::StridedDeviceAddressRegionKHR::default();

    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::ACCELERATION_STRUCTURE_KHR,
                        descriptor_count: 1,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 2,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("W9 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W9 alloc_dset: {e:?}"))?[0];

    let tlas_arr = [scene.tlas];
    let mut as_write = vk::WriteDescriptorSetAccelerationStructureKHR::default()
        .acceleration_structures(&tlas_arr);
    let mut w_as = vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .push_next(&mut as_write);
    w_as.descriptor_count = 1;
    let ray_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.ray_vram.buf)
        .range((n_rays * 16) as u64)];
    let hit_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.hit_vram.buf)
        .range((n_rays * 4) as u64)];
    let writes = [
        w_as,
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&ray_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&hit_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W9 create_qp: {e:?}"))?;

    let run_rt_pipe = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, pipe);
            ctx.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::RAY_TRACING_KHR,
                pl,
                0,
                &[dset],
                &[],
            );
            rt_ext.cmd_trace_rays(
                cb,
                &rg_reg,
                &ms_reg,
                &ht_reg,
                &call_reg,
                RT_HEAVY_DIM,
                RT_HEAVY_DIM,
                1,
            );
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::RAY_TRACING_SHADER_KHR,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_rt_pipe()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_rt_pipe()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    let (got_hits, exp_hits) = scene.verify_hits(ctx, "W9")?;
    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let mrays_per_s = (n_rays as f64) / gpu_med;
    println!(
        "W9_RT_PIPELINE rays={} tris={} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} hits={}/{} mrays_s={:.2} PASS",
        n_rays, num_tris, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, got_hits, exp_hits, mrays_per_s
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(ch_mod, None);
        ctx.device.destroy_shader_module(ms_mod, None);
        ctx.device.destroy_shader_module(rg_mod, None);
    }
    ctx.free_buf(sbt_buf);
    scene.free(ctx);
    Ok(())
}


struct MultiBounceScene {
    dim: u32,
    n_rays: usize,
    num_tris: usize,
    coords: Vec<(f32, f32)>,
    as_build_us: f64,
    v0_s: BufAlloc,
    v0_v: BufAlloc,
    b0_buf: BufAlloc,
    b0_scr: BufAlloc,
    blas0: vk::AccelerationStructureKHR,
    v1_s: BufAlloc,
    v1_v: BufAlloc,
    b1_buf: BufAlloc,
    b1_scr: BufAlloc,
    blas1: vk::AccelerationStructureKHR,
    inst_stage: BufAlloc,
    inst_vram: BufAlloc,
    tlas_buf: BufAlloc,
    tlas_scratch: BufAlloc,
    tlas: vk::AccelerationStructureKHR,
    ray_stage: BufAlloc,
    ray_vram: BufAlloc,
    out_vram: BufAlloc,
    out_stage: BufAlloc,
}

impl MultiBounceScene {
    fn build(ctx: &VkCtx, occ_sbt_offset: u32, tag: &str) -> Result<Self, String> {
        let build_blas = |tris: &[f32]| -> Result<
            (BufAlloc, BufAlloc, BufAlloc, BufAlloc, vk::AccelerationStructureKHR, u64),
            String,
        > {
            let num_tris = tris.len() / 9;
            let tri_bytes: Vec<u8> = tris.iter().flat_map(|f| f.to_le_bytes()).collect();
            let v_stage =
                ctx.alloc_host_buf(tri_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            ctx.write_host(&v_stage, &tri_bytes)?;
            let v_vram = ctx.alloc_vram_buf(
                tri_bytes.len() as u64,
                vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                    | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                    | vk::BufferUsageFlags::TRANSFER_DST,
            )?;
            ctx.copy_buf_sync(&v_stage, &v_vram, tri_bytes.len() as u64)?;
            let vva = ctx.buffer_va(v_vram.buf);
            let blas_geom = [vk::AccelerationStructureGeometryKHR {
                geometry_type: vk::GeometryTypeKHR::TRIANGLES,
                flags: vk::GeometryFlagsKHR::OPAQUE,
                geometry: vk::AccelerationStructureGeometryDataKHR {
                    triangles: vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                        .vertex_format(vk::Format::R32G32B32_SFLOAT)
                        .vertex_data(vk::DeviceOrHostAddressConstKHR { device_address: vva })
                        .vertex_stride(12)
                        .max_vertex((num_tris * 3 - 1) as u32)
                        .index_type(vk::IndexType::NONE_KHR),
                },
                ..Default::default()
            }];
            let blas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
                .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
                .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
                .geometries(&blas_geom);
            let mut blas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
            unsafe {
                ctx.accel_ext.get_acceleration_structure_build_sizes(
                    vk::AccelerationStructureBuildTypeKHR::DEVICE,
                    &blas_info,
                    &[num_tris as u32],
                    &mut blas_sizes,
                );
            }
            let blas_buf = ctx.alloc_vram_buf(
                blas_sizes.acceleration_structure_size,
                vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                    | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            )?;
            let scratch_sz = blas_sizes.build_scratch_size.max(4096) + ctx.scratch_align;
            let scratch_buf = ctx.alloc_vram_buf(
                scratch_sz,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
            )?;
            let scratch_va = (ctx.buffer_va(scratch_buf.buf) + ctx.scratch_align - 1)
                & !(ctx.scratch_align - 1);
            let blas = unsafe {
                ctx.accel_ext.create_acceleration_structure(
                    &vk::AccelerationStructureCreateInfoKHR::default()
                        .buffer(blas_buf.buf)
                        .size(blas_sizes.acceleration_structure_size)
                        .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL),
                    None,
                )
            }
            .map_err(|e| format!("{tag} create_as(BLAS): {e:?}"))?;
            let mut blas_cmd = blas_info;
            blas_cmd.dst_acceleration_structure = blas;
            blas_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
                device_address: scratch_va,
            };
            let blas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
                primitive_count: num_tris as u32,
                ..Default::default()
            }];
            ctx.submit_sync(|cb| unsafe {
                ctx.accel_ext
                    .cmd_build_acceleration_structures(cb, &[blas_cmd], &[&blas_ranges[..]]);
            })?;
            let blas_va = unsafe {
                ctx.accel_ext.get_acceleration_structure_device_address(
                    &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                        .acceleration_structure(blas),
                )
            };
            Ok((v_stage, v_vram, blas_buf, scratch_buf, blas, blas_va))
        };

        let as_build_t0 = Instant::now();
        // Receiver plane (2 tris, [-0.8, 0.8]^2 at z = -2.0).
        let recv_tris: Vec<f32> = vec![
            -0.8, -0.8, -2.0, 0.8, -0.8, -2.0, 0.8, 0.8, -2.0,
            -0.8, -0.8, -2.0, 0.8, 0.8, -2.0, -0.8, 0.8, -2.0,
        ];
        let (v0_s, v0_v, b0_buf, b0_scr, blas0, blas0_va) = build_blas(&recv_tris)?;

        // Occluder mesh (16x16 quads = 512 tris across [-0.5, 0.5]^2 at z ~ -1.0).
        let mut occ_tris = Vec::with_capacity(512 * 9);
        let dx = 1.0f32 / 16.0;
        let dy = 1.0f32 / 16.0;
        for row in 0..16u32 {
            for col in 0..16u32 {
                let x0 = -0.5 + (col as f32) * dx;
                let x1 = x0 + dx;
                let y0 = -0.5 + (row as f32) * dy;
                let y1 = y0 + dy;
                let z = -1.0 - 0.1 * ((row & 1) as f32);
                occ_tris.extend_from_slice(&[x0, y0, z, x1, y0, z, x1, y1, z]);
                occ_tris.extend_from_slice(&[x0, y0, z, x1, y1, z, x0, y1, z]);
            }
        }
        let (v1_s, v1_v, b1_buf, b1_scr, blas1, blas1_va) = build_blas(&occ_tris)?;
        let num_tris = recv_tris.len() / 9 + occ_tris.len() / 9;

        let mut inst_bytes = Vec::with_capacity(128);
        inst_bytes.extend_from_slice(&encode_vk_instance_masked(blas0_va, 0, 0x01));
        inst_bytes.extend_from_slice(&encode_vk_instance_masked(blas1_va, occ_sbt_offset, 0x02));
        let inst_stage = ctx.alloc_host_buf(256, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&inst_stage, &inst_bytes)?;
        let inst_vram = ctx.alloc_vram_buf(
            256,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&inst_stage, &inst_vram, 128)?;
        let iva = ctx.buffer_va(inst_vram.buf);
        let tlas_geom = [vk::AccelerationStructureGeometryKHR {
            geometry_type: vk::GeometryTypeKHR::INSTANCES,
            geometry: vk::AccelerationStructureGeometryDataKHR {
                instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                    .array_of_pointers(false)
                    .data(vk::DeviceOrHostAddressConstKHR { device_address: iva }),
            },
            ..Default::default()
        }];
        let tlas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
            .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
            .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
            .geometries(&tlas_geom);
        let mut tlas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
        unsafe {
            ctx.accel_ext.get_acceleration_structure_build_sizes(
                vk::AccelerationStructureBuildTypeKHR::DEVICE,
                &tlas_info,
                &[2u32],
                &mut tlas_sizes,
            );
        }
        let tlas_buf = ctx.alloc_vram_buf(
            tlas_sizes.acceleration_structure_size,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let tlas_scratch = ctx.alloc_vram_buf(
            tlas_sizes.build_scratch_size.max(4096) + ctx.scratch_align,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let tlas_scratch_va =
            (ctx.buffer_va(tlas_scratch.buf) + ctx.scratch_align - 1) & !(ctx.scratch_align - 1);
        let tlas = unsafe {
            ctx.accel_ext.create_acceleration_structure(
                &vk::AccelerationStructureCreateInfoKHR::default()
                    .buffer(tlas_buf.buf)
                    .size(tlas_sizes.acceleration_structure_size)
                    .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL),
                None,
            )
        }
        .map_err(|e| format!("{tag} create_as(TLAS): {e:?}"))?;
        let mut tlas_cmd = tlas_info;
        tlas_cmd.dst_acceleration_structure = tlas;
        tlas_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
            device_address: tlas_scratch_va,
        };
        let tlas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
            primitive_count: 2,
            ..Default::default()
        }];
        ctx.submit_sync(|cb| unsafe {
            ctx.accel_ext
                .cmd_build_acceleration_structures(cb, &[tlas_cmd], &[&tlas_ranges[..]]);
        })?;
        let as_build_us = as_build_t0.elapsed().as_secs_f64() * 1_000_000.0;

        let dim = RT_HEAVY_DIM;
        let n_rays = (dim * dim) as usize;
        let mut ray_bytes = Vec::with_capacity(n_rays * 16);
        let mut coords = Vec::with_capacity(n_rays);
        for gy in 0..dim {
            for gx in 0..dim {
                let rx = -0.95 + (gx as f32 + 0.5) * (1.90 / dim as f32);
                let ry = -0.95 + (gy as f32 + 0.5) * (1.90 / dim as f32);
                coords.push((rx, ry));
                for f in [rx, ry, 0.0f32, 0.0f32] {
                    ray_bytes.extend_from_slice(&f.to_le_bytes());
                }
            }
        }
        let ray_stage =
            ctx.alloc_host_buf((n_rays * 16) as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
        ctx.write_host(&ray_stage, &ray_bytes)?;
        let ray_vram = ctx.alloc_vram_buf(
            (n_rays * 16) as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
        )?;
        ctx.copy_buf_sync(&ray_stage, &ray_vram, (n_rays * 16) as u64)?;
        let out_vram = ctx.alloc_vram_buf(
            (n_rays * 4) as u64,
            vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        let out_stage =
            ctx.alloc_host_buf((n_rays * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST)?;

        Ok(Self {
            dim,
            n_rays,
            num_tris,
            coords,
            as_build_us,
            v0_s,
            v0_v,
            b0_buf,
            b0_scr,
            blas0,
            v1_s,
            v1_v,
            b1_buf,
            b1_scr,
            blas1,
            inst_stage,
            inst_vram,
            tlas_buf,
            tlas_scratch,
            tlas,
            ray_stage,
            ray_vram,
            out_vram,
            out_stage,
        })
    }

    fn free(self, ctx: &VkCtx) {
        unsafe {
            ctx.accel_ext.destroy_acceleration_structure(self.tlas, None);
            ctx.accel_ext.destroy_acceleration_structure(self.blas1, None);
            ctx.accel_ext.destroy_acceleration_structure(self.blas0, None);
        }
        ctx.free_buf(self.out_stage);
        ctx.free_buf(self.out_vram);
        ctx.free_buf(self.ray_vram);
        ctx.free_buf(self.ray_stage);
        ctx.free_buf(self.tlas_scratch);
        ctx.free_buf(self.tlas_buf);
        ctx.free_buf(self.inst_vram);
        ctx.free_buf(self.inst_stage);
        ctx.free_buf(self.b1_scr);
        ctx.free_buf(self.b1_buf);
        ctx.free_buf(self.v1_v);
        ctx.free_buf(self.v1_s);
        ctx.free_buf(self.b0_scr);
        ctx.free_buf(self.b0_buf);
        ctx.free_buf(self.v0_v);
        ctx.free_buf(self.v0_s);
    }
}

fn run_rt_multibounce(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    let Some(rt_ext) = ctx.rt_pipe_ext.as_ref() else {
        println!("W10_RT_MULTIBOUNCE SKIPPED (--skip-rt or VK_KHR_ray_tracing_pipeline unavailable)");
        return Ok(());
    };
    let scene = MultiBounceScene::build(ctx, 0, "W10")?;
    let dim = scene.dim;
    let n_rays = scene.n_rays;
    let num_tris = scene.num_tris;
    let as_build_us = scene.as_build_us;

    let cold_t0 = Instant::now();
    let rg_mod = ctx.create_shader(&spv_w10_raygen())?;
    let ms0_mod = ctx.create_shader(&spv_w10_miss(1))?;
    let ms1_mod = ctx.create_shader(&spv_w10_miss(3))?;
    let ch_mod = ctx.create_shader(&spv_w10_closest_hit())?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR | vk::ShaderStageFlags::CLOSEST_HIT_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("W10 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("W10 create_pl: {e:?}"))?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(rg_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms0_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms1_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch_mod)
            .name(c"main"),
    ];
    let groups = [
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(1)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(2)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(3)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
    ];
    let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
        .stages(&stages)
        .groups(&groups)
        .max_pipeline_ray_recursion_depth(2)
        .layout(pl);
    let pipe = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W10 create_rt_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W10 create_rt_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let handle_size = ctx.sbt_handle_size as usize;
    let handle_align = (ctx.sbt_handle_align as usize).max(1);
    let base_align = (ctx.sbt_base_align as usize).max(handle_align).max(64);
    let stride = (handle_size + handle_align - 1) & !(handle_align - 1);
    let miss_span = (2 * stride + base_align - 1) & !(base_align - 1);
    let sbt_len = base_align + miss_span + base_align;
    let handles = unsafe { rt_ext.get_ray_tracing_shader_group_handles(pipe, 0, 4, 4 * handle_size) }
        .map_err(|e| format!("W10 get_rt_handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; sbt_len];
    sbt_bytes[0..handle_size].copy_from_slice(&handles[0..handle_size]);
    sbt_bytes[base_align..base_align + handle_size]
        .copy_from_slice(&handles[handle_size..2 * handle_size]);
    sbt_bytes[base_align + stride..base_align + stride + handle_size]
        .copy_from_slice(&handles[2 * handle_size..3 * handle_size]);
    sbt_bytes[base_align + miss_span..base_align + miss_span + handle_size]
        .copy_from_slice(&handles[3 * handle_size..4 * handle_size]);

    let sbt_buf = ctx.alloc_host_buf(
        sbt_len as u64,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.write_host(&sbt_buf, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_buf.buf);
    let rg_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va,
        stride: stride as u64,
        size: stride as u64,
    };
    let ms_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + base_align as u64,
        stride: stride as u64,
        size: (stride * 2) as u64,
    };
    let ht_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + (base_align + miss_span) as u64,
        stride: stride as u64,
        size: stride as u64,
    };
    let call_reg = vk::StridedDeviceAddressRegionKHR::default();

    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::ACCELERATION_STRUCTURE_KHR,
                        descriptor_count: 1,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 2,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("W10 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W10 alloc_dset: {e:?}"))?[0];

    let tlas_arr = [scene.tlas];
    let mut as_write = vk::WriteDescriptorSetAccelerationStructureKHR::default()
        .acceleration_structures(&tlas_arr);
    let mut w_as = vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .push_next(&mut as_write);
    w_as.descriptor_count = 1;
    let ray_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.ray_vram.buf)
        .range((n_rays * 16) as u64)];
    let out_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.out_vram.buf)
        .range((n_rays * 4) as u64)];
    let writes = [
        w_as,
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&ray_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&out_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W10 create_qp: {e:?}"))?;

    let run_mb = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, pipe);
            ctx.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::RAY_TRACING_KHR,
                pl,
                0,
                &[dset],
                &[],
            );
            rt_ext.cmd_trace_rays(cb, &rg_reg, &ms_reg, &ht_reg, &call_reg, dim, dim, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::RAY_TRACING_SHADER_KHR,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_mb()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_mb()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    ctx.copy_buf_sync(&scene.out_vram, &scene.out_stage, (n_rays * 4) as u64)?;
    let raw = ctx.read_host(&scene.out_stage, n_rays * 4)?;
    let mut sky = 0usize;
    let mut shadowed = 0usize;
    let mut lit = 0usize;
    for i in 0..n_rays {
        let v = u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
        let (rx, ry) = scene.coords[i];
        let ax = rx.abs();
        let ay = ry.abs();
        match v {
            1 => {
                sky += 1;
                if ax < 0.8 - 1e-4 && ay < 0.8 - 1e-4 {
                    return Err(format!("W10 ray {i} ({rx},{ry}) got sky(1) inside receiver"));
                }
            }
            2 => {
                shadowed += 1;
                if ax > 0.5 + 1e-4 || ay > 0.5 + 1e-4 {
                    return Err(format!("W10 ray {i} ({rx},{ry}) got shadowed(2) outside occluder"));
                }
            }
            3 => {
                lit += 1;
                if (ax > 0.8 + 1e-4 || ay > 0.8 + 1e-4) || (ax < 0.5 - 1e-4 && ay < 0.5 - 1e-4) {
                    return Err(format!("W10 ray {i} ({rx},{ry}) got lit(3) in invalid region"));
                }
            }
            other => return Err(format!("W10 ray {i} ({rx},{ry}) unexpected payload {other}")),
        }
    }
    if sky == 0 || shadowed == 0 || lit == 0 || sky + shadowed + lit != n_rays {
        return Err(format!(
            "W10 invalid counts: sky={sky} shadowed={shadowed} lit={lit} total={n_rays}"
        ));
    }

    let total_rays = n_rays + shadowed + lit;
    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let mrays_per_s = (total_rays as f64) / gpu_med;
    println!(
        "W10_RT_MULTIBOUNCE prim_rays={} total_rays={} tris={} sky={} shadowed={} lit={} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} mrays_s={:.2} PASS",
        n_rays, total_rays, num_tris, sky, shadowed, lit, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, mrays_per_s
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(ch_mod, None);
        ctx.device.destroy_shader_module(ms1_mod, None);
        ctx.device.destroy_shader_module(ms0_mod, None);
        ctx.device.destroy_shader_module(rg_mod, None);
    }
    ctx.free_buf(sbt_buf);
    scene.free(ctx);
    Ok(())
}


fn run_rt_multi_hitgroup(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    let Some(rt_ext) = ctx.rt_pipe_ext.as_ref() else {
        println!(
            "W11_RT_MULTI_HITGROUP SKIPPED (--skip-rt or VK_KHR_ray_tracing_pipeline unavailable)"
        );
        return Ok(());
    };
    let scene = MultiBounceScene::build(ctx, 1, "W11")?;
    let dim = scene.dim;
    let n_rays = scene.n_rays;
    let num_tris = scene.num_tris;
    let as_build_us = scene.as_build_us;

    let inv_len = 1.0f32 / (0.25f32 * 0.25 + 0.25 * 0.25 + 0.85 * 0.85).sqrt();
    let light_dir = [0.25 * inv_len, 0.25 * inv_len, 0.85 * inv_len];

    let cold_t0 = Instant::now();
    let rg_mod = ctx.create_shader(&spv_rt_raygen_with_mask(0xff))?;
    let ms0_mod = ctx.create_shader(&spv_w10_miss(0))?;
    let ms1_mod = ctx.create_shader(&spv_w10_miss(3))?;
    let ch0_mod = ctx.create_shader(&spv_closest_hit_shadow(light_dir))?;
    let ch1_mod = ctx.create_shader(&spv_write_incoming_payload(ExecutionModel::ClosestHitKHR, 1))?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR | vk::ShaderStageFlags::CLOSEST_HIT_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("W11 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("W11 create_pl: {e:?}"))?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(rg_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms0_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms1_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch0_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch1_mod)
            .name(c"main"),
    ];
    let groups = [
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(1)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(2)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(3)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(4)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
    ];
    let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
        .stages(&stages)
        .groups(&groups)
        .max_pipeline_ray_recursion_depth(2)
        .layout(pl);
    let pipe = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W11 create_rt_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W11 create_rt_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let handle_size = ctx.sbt_handle_size as usize;
    let handle_align = (ctx.sbt_handle_align as usize).max(1);
    let base_align = (ctx.sbt_base_align as usize).max(handle_align).max(64);
    let stride = (handle_size + handle_align - 1) & !(handle_align - 1);
    let miss_span = (2 * stride + base_align - 1) & !(base_align - 1);
    let hit_span = (2 * stride + base_align - 1) & !(base_align - 1);
    let sbt_len = base_align + miss_span + hit_span;
    let handles = unsafe { rt_ext.get_ray_tracing_shader_group_handles(pipe, 0, 5, 5 * handle_size) }
        .map_err(|e| format!("W11 get_rt_handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; sbt_len];
    sbt_bytes[0..handle_size].copy_from_slice(&handles[0..handle_size]);
    sbt_bytes[base_align..base_align + handle_size]
        .copy_from_slice(&handles[handle_size..2 * handle_size]);
    sbt_bytes[base_align + stride..base_align + stride + handle_size]
        .copy_from_slice(&handles[2 * handle_size..3 * handle_size]);
    let hit_off = base_align + miss_span;
    sbt_bytes[hit_off..hit_off + handle_size]
        .copy_from_slice(&handles[3 * handle_size..4 * handle_size]);
    sbt_bytes[hit_off + stride..hit_off + stride + handle_size]
        .copy_from_slice(&handles[4 * handle_size..5 * handle_size]);

    let sbt_buf = ctx.alloc_host_buf(
        sbt_len as u64,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.write_host(&sbt_buf, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_buf.buf);
    let rg_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va,
        stride: stride as u64,
        size: stride as u64,
    };
    let ms_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + base_align as u64,
        stride: stride as u64,
        size: (stride * 2) as u64,
    };
    let ht_reg = vk::StridedDeviceAddressRegionKHR {
        device_address: sbt_va + hit_off as u64,
        stride: stride as u64,
        size: (stride * 2) as u64,
    };
    let call_reg = vk::StridedDeviceAddressRegionKHR::default();

    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::ACCELERATION_STRUCTURE_KHR,
                        descriptor_count: 1,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 2,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("W11 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W11 alloc_dset: {e:?}"))?[0];

    let tlas_arr = [scene.tlas];
    let mut as_write = vk::WriteDescriptorSetAccelerationStructureKHR::default()
        .acceleration_structures(&tlas_arr);
    let mut w_as = vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .push_next(&mut as_write);
    w_as.descriptor_count = 1;
    let ray_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.ray_vram.buf)
        .range((n_rays * 16) as u64)];
    let out_bi = [vk::DescriptorBufferInfo::default()
        .buffer(scene.out_vram.buf)
        .range((n_rays * 4) as u64)];
    let writes = [
        w_as,
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&ray_bi),
        vk::WriteDescriptorSet::default()
            .dst_set(dset)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&out_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W11 create_qp: {e:?}"))?;

    let run_mh = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, pipe);
            ctx.device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::RAY_TRACING_KHR,
                pl,
                0,
                &[dset],
                &[],
            );
            rt_ext.cmd_trace_rays(cb, &rg_reg, &ms_reg, &ht_reg, &call_reg, dim, dim, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::RAY_TRACING_SHADER_KHR,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_mh()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_mh()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    ctx.copy_buf_sync(&scene.out_vram, &scene.out_stage, (n_rays * 4) as u64)?;
    let raw = ctx.read_host(&scene.out_stage, n_rays * 4)?;
    let mut sky = 0usize;
    let mut occ = 0usize;
    let mut shadowed = 0usize;
    let mut lit = 0usize;
    let slope_xy = 0.25f32 / 0.85f32;
    let shadow_hits_row = |rx: f32, ry: f32, eps: f32| -> bool {
        for row in 0..16u32 {
            let dz = 1.0f32 - 0.1f32 * ((row & 1) as f32);
            let px = rx + dz * slope_xy;
            let py = ry + dz * slope_xy;
            let y0 = -0.5f32 + (row as f32) / 16.0;
            let y1 = y0 + 1.0 / 16.0;
            if px >= -0.5 - eps && px <= 0.5 + eps && py >= y0 - eps && py <= y1 + eps {
                return true;
            }
        }
        false
    };
    for i in 0..n_rays {
        let v = u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().unwrap());
        let (rx, ry) = scene.coords[i];
        let ax = rx.abs();
        let ay = ry.abs();
        match v {
            0 => {
                sky += 1;
                if ax < 0.8 - 1e-4 && ay < 0.8 - 1e-4 {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got sky(0) inside scene"));
                }
            }
            1 => {
                occ += 1;
                if ax > 0.5 + 1e-4 || ay > 0.5 + 1e-4 {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got occ(1) outside occluder"));
                }
            }
            2 => {
                shadowed += 1;
                if ax > 0.8 + 1e-4 || ay > 0.8 + 1e-4 || (ax < 0.5 - 1e-4 && ay < 0.5 - 1e-4) {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got shadowed(2) outside receiver ring"));
                }
                if !shadow_hits_row(rx, ry, 1e-3) {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got shadowed(2) without row intersection"));
                }
            }
            3 => {
                lit += 1;
                if ax > 0.8 + 1e-4 || ay > 0.8 + 1e-4 || (ax < 0.5 - 1e-4 && ay < 0.5 - 1e-4) {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got lit(3) outside receiver ring"));
                }
                if shadow_hits_row(rx, ry, -1e-3) {
                    return Err(format!("W11 ray {i} ({rx},{ry}) got lit(3) despite interior row hit"));
                }
            }
            other => return Err(format!("W11 ray {i} ({rx},{ry}) unexpected payload {other}")),
        }
    }
    if sky == 0 || occ == 0 || shadowed == 0 || lit == 0 || sky + occ + shadowed + lit != n_rays {
        return Err(format!(
            "W11 invalid counts: sky={sky} occ={occ} shadowed={shadowed} lit={lit} total={n_rays}"
        ));
    }

    let total_rays = n_rays + shadowed + lit;
    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let mrays_per_s = (total_rays as f64) / gpu_med;
    println!(
        "W11_RT_MULTI_HITGROUP prim_rays={} total_rays={} tris={} sky={} occ={} shadowed={} lit={} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} mrays_s={:.2} PASS",
        n_rays, total_rays, num_tris, sky, occ, shadowed, lit, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, mrays_per_s
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(ch1_mod, None);
        ctx.device.destroy_shader_module(ch0_mod, None);
        ctx.device.destroy_shader_module(ms1_mod, None);
        ctx.device.destroy_shader_module(ms0_mod, None);
        ctx.device.destroy_shader_module(rg_mod, None);
    }
    ctx.free_buf(sbt_buf);
    scene.free(ctx);
    Ok(())
}

fn run_rt_instanced_transforms(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    let Some(rt_ext) = ctx.rt_pipe_ext.as_ref() else {
        println!("W13_RT_INSTANCED_TRANSFORMS SKIPPED (--skip-rt or VK_KHR_ray_tracing_pipeline unavailable)");
        return Ok(());
    };

    // Single unit [0, 1]^2 quad BLAS (2 triangles at z = -2.0).
    let tris: Vec<f32> = vec![
        0.0, 0.0, -2.0, 1.0, 0.0, -2.0, 1.0, 1.0, -2.0,
        0.0, 0.0, -2.0, 1.0, 1.0, -2.0, 0.0, 1.0, -2.0,
    ];
    let tri_bytes: Vec<u8> = tris.iter().flat_map(|f| f.to_le_bytes()).collect();
    let v_stage = ctx.alloc_host_buf(tri_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&v_stage, &tri_bytes)?;
    let v_vram = ctx.alloc_vram_buf(
        tri_bytes.len() as u64,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
            | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&v_stage, &v_vram, tri_bytes.len() as u64)?;
    let vva = ctx.buffer_va(v_vram.buf);

    let as_build_t0 = Instant::now();
    let blas_geom = [vk::AccelerationStructureGeometryKHR {
        geometry_type: vk::GeometryTypeKHR::TRIANGLES,
        flags: vk::GeometryFlagsKHR::OPAQUE,
        geometry: vk::AccelerationStructureGeometryDataKHR {
            triangles: vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                .vertex_format(vk::Format::R32G32B32_SFLOAT)
                .vertex_data(vk::DeviceOrHostAddressConstKHR { device_address: vva })
                .vertex_stride(12)
                .max_vertex(5)
                .index_type(vk::IndexType::NONE_KHR),
        },
        ..Default::default()
    }];
    let blas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
        .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .geometries(&blas_geom);
    let mut blas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
    unsafe {
        ctx.accel_ext.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE,
            &blas_info,
            &[2u32],
            &mut blas_sizes,
        );
    }
    let blas_buf = ctx.alloc_vram_buf(
        blas_sizes.acceleration_structure_size,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let b_scratch_sz = blas_sizes.build_scratch_size.max(4096) + ctx.scratch_align;
    let b_scratch = ctx.alloc_vram_buf(
        b_scratch_sz,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let b_scratch_va = (ctx.buffer_va(b_scratch.buf) + ctx.scratch_align - 1) & !(ctx.scratch_align - 1);
    let blas = unsafe {
        ctx.accel_ext.create_acceleration_structure(
            &vk::AccelerationStructureCreateInfoKHR::default()
                .buffer(blas_buf.buf)
                .size(blas_sizes.acceleration_structure_size)
                .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL),
            None,
        )
    }
    .map_err(|e| format!("W13 create_as(BLAS): {e:?}"))?;
    let mut blas_cmd = blas_info;
    blas_cmd.dst_acceleration_structure = blas;
    blas_cmd.scratch_data = vk::DeviceOrHostAddressKHR { device_address: b_scratch_va };
    let blas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
        primitive_count: 2,
        ..Default::default()
    }];
    ctx.submit_sync(|cb| unsafe {
        ctx.accel_ext.cmd_build_acceleration_structures(cb, &[blas_cmd], &[&blas_ranges[..]]);
    })?;
    let blas_va = unsafe {
        ctx.accel_ext.get_acceleration_structure_device_address(
            &vk::AccelerationStructureDeviceAddressInfoKHR::default().acceleration_structure(blas),
        )
    };

    const INST_GRID: u32 = 8;
    const INST_COUNT: usize = (INST_GRID * INST_GRID) as usize;
    let mut inst_bytes = Vec::with_capacity(INST_COUNT * 64);
    for row in 0..INST_GRID {
        for col in 0..INST_GRID {
            let tx = -1.0f32 + (col as f32) * 0.25;
            let ty = -1.0f32 + (row as f32) * 0.25;
            let idx = row * INST_GRID + col;
            inst_bytes.extend_from_slice(&encode_vk_instance_xform(blas_va, 0.25, 0.25, tx, ty, idx));
        }
    }
    let inst_stage = ctx.alloc_host_buf(inst_bytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&inst_stage, &inst_bytes)?;
    let inst_vram = ctx.alloc_vram_buf(
        inst_bytes.len() as u64,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
            | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&inst_stage, &inst_vram, inst_bytes.len() as u64)?;
    let iva = ctx.buffer_va(inst_vram.buf);
    let tlas_geom = [vk::AccelerationStructureGeometryKHR {
        geometry_type: vk::GeometryTypeKHR::INSTANCES,
        geometry: vk::AccelerationStructureGeometryDataKHR {
            instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                .array_of_pointers(false)
                .data(vk::DeviceOrHostAddressConstKHR { device_address: iva }),
        },
        ..Default::default()
    }];
    let tlas_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
        .flags(vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .geometries(&tlas_geom);
    let mut tlas_sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
    unsafe {
        ctx.accel_ext.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE,
            &tlas_info,
            &[INST_COUNT as u32],
            &mut tlas_sizes,
        );
    }
    let tlas_buf = ctx.alloc_vram_buf(
        tlas_sizes.acceleration_structure_size,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let t_scratch_sz = tlas_sizes.build_scratch_size.max(4096) + ctx.scratch_align;
    let t_scratch = ctx.alloc_vram_buf(
        t_scratch_sz,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let t_scratch_va = (ctx.buffer_va(t_scratch.buf) + ctx.scratch_align - 1) & !(ctx.scratch_align - 1);
    let tlas = unsafe {
        ctx.accel_ext.create_acceleration_structure(
            &vk::AccelerationStructureCreateInfoKHR::default()
                .buffer(tlas_buf.buf)
                .size(tlas_sizes.acceleration_structure_size)
                .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL),
            None,
        )
    }
    .map_err(|e| format!("W13 create_as(TLAS): {e:?}"))?;
    let mut tlas_cmd = tlas_info;
    tlas_cmd.dst_acceleration_structure = tlas;
    tlas_cmd.scratch_data = vk::DeviceOrHostAddressKHR { device_address: t_scratch_va };
    let tlas_ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
        primitive_count: INST_COUNT as u32,
        ..Default::default()
    }];
    ctx.submit_sync(|cb| unsafe {
        ctx.accel_ext.cmd_build_acceleration_structures(cb, &[tlas_cmd], &[&tlas_ranges[..]]);
    })?;
    let as_build_us = as_build_t0.elapsed().as_secs_f64() * 1_000_000.0;

    let n_rays = (RT_HEAVY_DIM * RT_HEAVY_DIM) as usize;
    let mut ray_bytes = Vec::with_capacity(n_rays * 16);
    let mut expected_vals = Vec::with_capacity(n_rays);
    for gy in 0..RT_HEAVY_DIM {
        for gx in 0..RT_HEAVY_DIM {
            let rx = -1.0 + (gx as f32 + 0.5) * (2.0 / RT_HEAVY_DIM as f32);
            let ry = -1.0 + (gy as f32 + 0.5) * (2.0 / RT_HEAVY_DIM as f32);
            for f in [rx, ry, 0.0f32, 0.0f32] {
                ray_bytes.extend_from_slice(&f.to_le_bytes());
            }
            let cell_rays = RT_HEAVY_DIM / INST_GRID;
            let col = (gx / cell_rays).min(INST_GRID - 1);
            let row = (gy / cell_rays).min(INST_GRID - 1);
            let inst_id = row * INST_GRID + col;
            expected_vals.push((1u32 << 16) | (inst_id << 8) | inst_id);
        }
    }
    let ray_stage = ctx.alloc_host_buf((n_rays * 16) as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&ray_stage, &ray_bytes)?;
    let ray_vram = ctx.alloc_vram_buf(
        (n_rays * 16) as u64,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&ray_stage, &ray_vram, (n_rays * 16) as u64)?;
    let hit_vram = ctx.alloc_vram_buf(
        (n_rays * 4) as u64,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC,
    )?;
    let hit_stage = ctx.alloc_host_buf((n_rays * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST)?;

    let cold_t0 = Instant::now();
    let rg_mod = ctx.create_shader(&spv_w9_raygen())?;
    let ms_mod = ctx.create_shader(&spv_w9_miss())?;
    let ch_mod = ctx.create_shader(&spv_w13_closest_hit())?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("W13 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("W13 create_pl: {e:?}"))?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(rg_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch_mod)
            .name(c"main"),
    ];
    let groups = [
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(1)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(2)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
    ];
    let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
        .stages(&stages)
        .groups(&groups)
        .max_pipeline_ray_recursion_depth(1)
        .layout(pl);
    let pipe = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W13 create_rt_pipelines: {e:?}"))?[0];
    let cold_compile_us = cold_t0.elapsed().as_secs_f64() * 1_000_000.0;
    let warm_t0 = Instant::now();
    let pipe_warm = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .map_err(|(_, e)| format!("W13 create_rt_pipelines(warm): {e:?}"))?[0];
    let warm_compile_us = warm_t0.elapsed().as_secs_f64() * 1_000_000.0;
    unsafe { ctx.device.destroy_pipeline(pipe_warm, None) };

    let handle_size = ctx.sbt_handle_size as usize;
    let handle_align = (ctx.sbt_handle_align as usize).max(1);
    let base_align = (ctx.sbt_base_align as usize).max(handle_align).max(64);
    let stride = (handle_size + handle_align - 1) & !(handle_align - 1);
    let sbt_len = base_align * 3;
    let handles = unsafe { rt_ext.get_ray_tracing_shader_group_handles(pipe, 0, 3, 3 * handle_size) }
        .map_err(|e| format!("W13 get_rt_handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; sbt_len];
    sbt_bytes[0..handle_size].copy_from_slice(&handles[0..handle_size]);
    sbt_bytes[base_align..base_align + handle_size]
        .copy_from_slice(&handles[handle_size..2 * handle_size]);
    sbt_bytes[2 * base_align..2 * base_align + handle_size]
        .copy_from_slice(&handles[2 * handle_size..3 * handle_size]);
    let sbt_buf = ctx.alloc_host_buf(
        sbt_len as u64,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.write_host(&sbt_buf, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_buf.buf);
    let rg_reg = vk::StridedDeviceAddressRegionKHR { device_address: sbt_va, stride: stride as u64, size: stride as u64 };
    let ms_reg = vk::StridedDeviceAddressRegionKHR { device_address: sbt_va + base_align as u64, stride: stride as u64, size: stride as u64 };
    let ht_reg = vk::StridedDeviceAddressRegionKHR { device_address: sbt_va + (2 * base_align) as u64, stride: stride as u64, size: stride as u64 };
    let call_reg = vk::StridedDeviceAddressRegionKHR::default();

    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize { ty: vk::DescriptorType::ACCELERATION_STRUCTURE_KHR, descriptor_count: 1 },
                    vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 2 },
                ]),
            None,
        )
    }
    .map_err(|e| format!("W13 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default().descriptor_pool(dpool).set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("W13 alloc_dset: {e:?}"))?[0];

    let tlas_arr = [tlas];
    let mut as_write = vk::WriteDescriptorSetAccelerationStructureKHR::default().acceleration_structures(&tlas_arr);
    let mut w_as = vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .push_next(&mut as_write);
    w_as.descriptor_count = 1;
    let ray_bi = [vk::DescriptorBufferInfo::default().buffer(ray_vram.buf).range((n_rays * 16) as u64)];
    let hit_bi = [vk::DescriptorBufferInfo::default().buffer(hit_vram.buf).range((n_rays * 4) as u64)];
    let writes = [
        w_as,
        vk::WriteDescriptorSet::default().dst_set(dset).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&ray_bi),
        vk::WriteDescriptorSet::default().dst_set(dset).dst_binding(2).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&hit_bi),
    ];
    unsafe { ctx.device.update_descriptor_sets(&writes, &[]) };

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W13 create_qp: {e:?}"))?;

    let run_rt_w13 = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, pipe);
            ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, pl, 0, &[dset], &[]);
            rt_ext.cmd_trace_rays(cb, &rg_reg, &ms_reg, &ht_reg, &call_reg, RT_HEAVY_DIM, RT_HEAVY_DIM, 1);
            let mb = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::RAY_TRACING_SHADER_KHR,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            );
        })
    };

    for _ in 0..5.min(timed_runs) {
        let _ = run_rt_w13()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_rt_w13()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    ctx.copy_buf_sync(&hit_vram, &hit_stage, (n_rays * 4) as u64)?;
    let out_bytes = ctx.read_host(&hit_stage, n_rays * 4)?;
    for (i, c) in out_bytes.chunks_exact(4).enumerate() {
        let got = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
        let exp = expected_vals[i];
        if got != exp {
            return Err(format!("W13 transform mismatch at ray {i}: got 0x{got:08x}, expected 0x{exp:08x}"));
        }
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    let mrays_per_s = (n_rays as f64) / gpu_med;
    println!(
        "W13_RT_INSTANCED_TRANSFORMS rays={} instances={} cold_compile_us={:.1} warm_compile_us={:.1} as_build_us={:.1} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} hits={}/{} mrays_s={:.2} PASS",
        n_rays, INST_COUNT, cold_compile_us, warm_compile_us, as_build_us, gpu_med, gpu_p95, wall_med, wall_p95, n_rays, n_rays, mrays_per_s
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(ch_mod, None);
        ctx.device.destroy_shader_module(ms_mod, None);
        ctx.device.destroy_shader_module(rg_mod, None);
        ctx.accel_ext.destroy_acceleration_structure(tlas, None);
        ctx.accel_ext.destroy_acceleration_structure(blas, None);
    }
    ctx.free_buf(sbt_buf);
    ctx.free_buf(hit_stage);
    ctx.free_buf(hit_vram);
    ctx.free_buf(ray_vram);
    ctx.free_buf(ray_stage);
    ctx.free_buf(t_scratch);
    ctx.free_buf(tlas_buf);
    ctx.free_buf(inst_vram);
    ctx.free_buf(inst_stage);
    ctx.free_buf(b_scratch);
    ctx.free_buf(blas_buf);
    ctx.free_buf(v_vram);
    ctx.free_buf(v_stage);
    Ok(())
}

fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let ctx = match VkCtx::new(cfg.skip_rt) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("init error: {e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = verify_heap_contract(&ctx) {
        eprintln!("heap contract failed: {e}");
        std::process::exit(1);
    }

    if let Some(cid) = cfg.soak_client {
        println!("SOAK_START client={} rounds={}", cid, cfg.soak_rounds);
        for r in 0..cfg.soak_rounds {
            let salt = 1.0 + (cid as f32) * 0.25 + (r as f32) * 0.03;
            let salt_byte = ((cid * 31 + r) & 0x7f) as u8;
            let salt_x = ((cid % 4) as f32 - 1.5) * 0.1;
            if let Err(e) = run_compute_and_calibration(&ctx, salt, 2, r == 0) {
                eprintln!("SOAK client={cid} round={r} compute failed: {e}");
                std::process::exit(1);
            }
            if let Err(e) = run_graphics(&ctx, salt_byte, 2) {
                eprintln!("SOAK client={cid} round={r} graphics failed: {e}");
                std::process::exit(1);
            }
            if let Err(e) = run_rt_ray_query(&ctx, salt_x, 2) {
                eprintln!("SOAK client={cid} round={r} rt failed: {e}");
                std::process::exit(1);
            }
        }
        println!(
            "SOAK_PASS client={} rounds={} completed=100%",
            cid, cfg.soak_rounds
        );
        return;
    }

    println!("RUN_ID {}", cfg.run_id);
    if !cfg.broaden_only {
        if let Err(e) = run_compute_and_calibration(&ctx, 1.25 + (cfg.run_id as f32) * 0.1, 50, true) {
            eprintln!("W1/W2 failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_graphics(&ctx, cfg.run_id as u8, 50) {
            eprintln!("W3 failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_ray_query(&ctx, 0.0, 30) {
            eprintln!("W4 failed: {e}");
            std::process::exit(1);
        }
    }
    if cfg.broaden {
        if let Err(e) = run_vram_bw(&ctx, 20) {
            eprintln!("W6_VRAM_BW failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_multi_draw_1080p(&ctx, 30) {
            eprintln!("W7_MULTI_DRAW_1080P failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_heavy(&ctx, 30) {
            eprintln!("W8_RT_HEAVY failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_pipeline(&ctx, 30) {
            eprintln!("W9_RT_PIPELINE failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_multibounce(&ctx, 30) {
            eprintln!("W10_RT_MULTIBOUNCE failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_multi_hitgroup(&ctx, 30) {
            eprintln!("W11_RT_MULTI_HITGROUP failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_indirect_draw_1080p(&ctx, 30) {
            eprintln!("W12_INDIRECT_DRAW_1080P failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_rt_instanced_transforms(&ctx, 30) {
            eprintln!("W13_RT_INSTANCED_TRANSFORMS failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_dynamic_rendering_mrt(&ctx, 30) {
            eprintln!("W14_DYNAMIC_RENDERING_MRT failed: {e}");
            std::process::exit(1);
        }
        if let Err(e) = run_compute_to_gfx_sync2(&ctx, 30) {
            eprintln!("W15_COMPUTE_TO_GFX_SYNC2 failed: {e}");
            std::process::exit(1);
        }
    }
    println!("BENCH_COMPLETE run_id={} ALL_PASS", cfg.run_id);
}

fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1f) as u32;
    let frac = (bits & 0x03ff) as u32;
    let f_bits = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut e = 127 - 14;
            let mut m = frac;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (frac << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (frac << 13)
    };
    f32::from_bits(f_bits)
}

fn spv_w14_mrt_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let pc_st = b.type_struct([v4f]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_pc_st = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let p_pc_v4f = b.type_pointer(None, StorageClass::PushConstant, v4f);
    let v_pc = b.variable(p_pc_st, None, StorageClass::PushConstant, None);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out2 = b.type_pointer(None, StorageClass::Output, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_pos = b.variable(p_in2, None, StorageClass::Input, None);
    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_uv = b.variable(p_out2, None, StorageClass::Output, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);

    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf_001 = b.constant_bit32(f32_t, 0.01f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p2 = b.load(v2f, None, in_pos, None, []).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let pc_ptr = b.access_chain(p_pc_v4f, None, v_pc, [c0]).unwrap();
    let pc = b.load(v4f, None, pc_ptr, None, []).unwrap();

    let px = b.composite_extract(f32_t, None, p2, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p2, [1]).unwrap();
    let u = b.composite_extract(f32_t, None, uv, [0]).unwrap();
    let v = b.composite_extract(f32_t, None, uv, [1]).unwrap();
    let dx = b.composite_extract(f32_t, None, pc, [0]).unwrap();
    let dy = b.composite_extract(f32_t, None, pc, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, pc, [2]).unwrap();
    let id_f = b.composite_extract(f32_t, None, pc, [3]).unwrap();

    let ox = b.f_add(f32_t, None, px, dx).unwrap();
    let oy = b.f_add(f32_t, None, py, dy).unwrap();
    let pos4 = b.composite_construct(v4f, None, [ox, oy, pz, cf1]).unwrap();
    let c_r = b.f_mul(f32_t, None, id_f, cf_001).unwrap();
    let col = b.composite_construct(v4f, None, [c_r, u, v, id_f]).unwrap();

    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [v_pc, in_pos, in_uv, out_pos, out_uv, out_col],
    );
    assemble(b)
}

fn spv_w14_mrt_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_in4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let p_out_u = b.type_pointer(None, StorageClass::Output, u32_t);

    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let in_col = b.variable(p_in4, None, StorageClass::Input, None);
    let out_albedo = b.variable(p_out4, None, StorageClass::Output, None);
    let out_normal = b.variable(p_out4, None, StorageClass::Output, None);
    let out_hdr = b.variable(p_out4, None, StorageClass::Output, None);
    let out_id = b.variable(p_out_u, None, StorageClass::Output, None);

    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_albedo, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_normal, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_hdr, Decoration::Location, [Operand::LiteralBit32(2)]);
    b.decorate(out_id, Decoration::Location, [Operand::LiteralBit32(3)]);

    let cf025 = b.constant_bit32(f32_t, 0.25f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cf15 = b.constant_bit32(f32_t, 1.5f32.to_bits());
    let cf2 = b.constant_bit32(f32_t, 2.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    let u = b.composite_extract(f32_t, None, uv, [0]).unwrap();
    let v = b.composite_extract(f32_t, None, uv, [1]).unwrap();
    let cx = b.composite_extract(f32_t, None, col, [0]).unwrap();
    let cy = b.composite_extract(f32_t, None, col, [1]).unwrap();
    let cz = b.composite_extract(f32_t, None, col, [2]).unwrap();
    let cw = b.composite_extract(f32_t, None, col, [3]).unwrap();

    let albedo = b.composite_construct(v4f, None, [u, v, cx, cf1]).unwrap();
    let nu = b.f_mul(f32_t, None, u, cf05).unwrap();
    let nx = b.f_add(f32_t, None, nu, cf025).unwrap();
    let nv = b.f_mul(f32_t, None, v, cf05).unwrap();
    let ny = b.f_add(f32_t, None, nv, cf025).unwrap();
    let normal = b.composite_construct(v4f, None, [nx, ny, cf1, cf1]).unwrap();

    let hx = b.f_mul(f32_t, None, cx, cf2).unwrap();
    let hy = b.f_mul(f32_t, None, cy, cf15).unwrap();
    let hz = b.f_mul(f32_t, None, cz, cf05).unwrap();
    let hdr = b.composite_construct(v4f, None, [hx, hy, hz, cf1]).unwrap();

    let cw_round = b.f_add(f32_t, None, cw, cf05).unwrap();
    let id_val = b.convert_f_to_u(u32_t, None, cw_round).unwrap();

    b.store(out_albedo, albedo, None, []).unwrap();
    b.store(out_normal, normal, None, []).unwrap();
    b.store(out_hdr, hdr, None, []).unwrap();
    b.store(out_id, id_val, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();

    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [in_uv, in_col, out_albedo, out_normal, out_hdr, out_id],
    );
    assemble(b)
}

fn run_dynamic_rendering_mrt(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    if !ctx.has_dynamic_rendering {
        return Err("W14 requires VK_KHR_dynamic_rendering / Vulkan 1.3 dynamicRendering".into());
    }
    const W: u32 = 1920;
    const H: u32 = 1080;
    const DRAWS: usize = 192;

    // Centered quad [-0.20, 0.20]^2 with UVs [0, 1]^2 (leaves corners cleared at (4,4))
    let verts: [[f32; 4]; 4] = [
        [-0.20, -0.20, 0.0, 0.0],
        [0.20, -0.20, 1.0, 0.0],
        [0.20, 0.20, 1.0, 1.0],
        [-0.20, 0.20, 0.0, 1.0],
    ];
    let idxs: [u32; 6] = [0, 1, 2, 0, 2, 3];
    let vbytes: Vec<u8> = verts.iter().flat_map(|v| v.iter().flat_map(|f| f.to_le_bytes())).collect();
    let ibytes: Vec<u8> = idxs.iter().flat_map(|i| i.to_le_bytes()).collect();

    let stage_vb = ctx.alloc_host_buf(vbytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    let stage_ib = ctx.alloc_host_buf(ibytes.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.write_host(&stage_vb, &vbytes)?;
    ctx.write_host(&stage_ib, &ibytes)?;
    let vram_vb = ctx.alloc_vram_buf(
        vbytes.len() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let vram_ib = ctx.alloc_vram_buf(
        ibytes.len() as u64,
        vk::BufferUsageFlags::INDEX_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    ctx.copy_buf_sync(&stage_vb, &vram_vb, vbytes.len() as u64)?;
    ctx.copy_buf_sync(&stage_ib, &vram_ib, ibytes.len() as u64)?;

    let alloc_vram_img = |format: vk::Format,
                          usage: vk::ImageUsageFlags,
                          aspect: vk::ImageAspectFlags|
     -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView), String> {
        let ici = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: W, height: H, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let im = unsafe { ctx.device.create_image(&ici, None) }
            .map_err(|e| format!("W14 create_image({format:?}): {e:?}"))?;
        let req = unsafe { ctx.device.get_image_memory_requirements(im) };
        let mem_idx = find_mem_type(
            &ctx.mem_props,
            req.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        )
        .ok_or("W14 no DEVICE_LOCAL memory type for image")?;
        let mem = unsafe {
            ctx.device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mem_idx),
                None,
            )
        }
        .map_err(|e| format!("W14 allocate_memory(img): {e:?}"))?;
        unsafe { ctx.device.bind_image_memory(im, mem, 0) }
            .map_err(|e| format!("W14 bind_image_memory: {e:?}"))?;
        let iv = unsafe {
            ctx.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(im)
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
        }
        .map_err(|e| format!("W14 create_image_view: {e:?}"))?;
        Ok((im, mem, iv))
    };

    let color_fmts = [
        vk::Format::R8G8B8A8_UNORM,
        vk::Format::R8G8B8A8_UNORM,
        vk::Format::R16G16B16A16_SFLOAT,
        vk::Format::R32_UINT,
    ];
    let mut color_targets = Vec::with_capacity(color_fmts.len());
    for &fmt in &color_fmts {
        color_targets.push(alloc_vram_img(
            fmt,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ImageAspectFlags::COLOR,
        )?);
    }
    let (dep_img, dep_mem, dep_iv) = alloc_vram_img(
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageAspectFlags::DEPTH,
    )?;

    let vs = ctx.create_shader(&spv_w14_mrt_vs())?;
    let fs = ctx.create_shader(&spv_w14_mrt_fs())?;
    let pc_range = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::VERTEX)
        .offset(0)
        .size(16)];
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().push_constant_ranges(&pc_range),
            None,
        )
    }
    .map_err(|e| format!("W14 create_pl: {e:?}"))?;

    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let v_bind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(16)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let v_attr = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(8),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&v_bind)
        .vertex_attribute_descriptions(&v_attr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
    let cb_atts = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA); 4];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cb_atts);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let mut pr_ci = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_fmts)
        .depth_attachment_format(vk::Format::D32_SFLOAT);
    let gpi = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb_st)
        .dynamic_state(&dyn_st)
        .layout(pl)
        .render_pass(vk::RenderPass::null())
        .push_next(&mut pr_ci);
    let pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpi], None)
    }
    .map_err(|(_, e)| format!("W14 create_graphics_pipelines: {e:?}"))?[0];

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W14 create_qp: {e:?}"))?;

    // Build 192 push-constant transforms: keep quads comfortably inside [-0.70, 0.70]^2 so
    // corner pixel (4, 4) preserves the distinct MRT clear values while center (960, 540)
    // deterministically resolves to draw 96 (z = 0.25, id = 42).
    let mut draw_pcs: Vec<[u8; 16]> = Vec::with_capacity(DRAWS);
    for d in 0..DRAWS {
        let (dx, dy, z, id_f) = if d == 96 {
            (0.0f32, 0.0f32, 0.25f32, 42.0f32)
        } else {
            let gx = (d % 16) as f32;
            let gy = (d / 16) as f32;
            let fx = (gx / 15.0 - 0.5) * 0.90;
            let fy = (gy / 11.0 - 0.5) * 0.90;
            let fz = 0.40 + ((d as f32) / (DRAWS as f32)) * 0.50;
            let fid = (10 + (d % 31)) as f32;
            (fx, fy, fz, fid)
        };
        let mut pc = [0u8; 16];
        pc[0..4].copy_from_slice(&dx.to_le_bytes());
        pc[4..8].copy_from_slice(&dy.to_le_bytes());
        pc[8..12].copy_from_slice(&z.to_le_bytes());
        pc[12..16].copy_from_slice(&id_f.to_le_bytes());
        draw_pcs.push(pc);
    }

    let vp = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D { width: W, height: H },
    }];
    let color_atts = [
        vk::RenderingAttachmentInfo::default()
            .image_view(color_targets[0].2)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.05, 0.10, 0.15, 1.0],
                },
            }),
        vk::RenderingAttachmentInfo::default()
            .image_view(color_targets[1].2)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.50, 0.50, 1.00, 1.0],
                },
            }),
        vk::RenderingAttachmentInfo::default()
            .image_view(color_targets[2].2)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.25, 0.50, 0.75, 1.0],
                },
            }),
        vk::RenderingAttachmentInfo::default()
            .image_view(color_targets[3].2)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    uint32: [7, 0, 0, 0],
                },
            }),
    ];
    let depth_att = vk::RenderingAttachmentInfo::default()
        .image_view(dep_iv)
        .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::DONT_CARE)
        .clear_value(vk::ClearValue {
            depth_stencil: vk::ClearDepthStencilValue {
                depth: 1.0,
                stencil: 0,
            },
        });
    let color_subr = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let depth_subr = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::DEPTH,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };

    let run_draw = || -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            let pre_barriers = [
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(color_targets[0].0)
                    .subresource_range(color_subr),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(color_targets[1].0)
                    .subresource_range(color_subr),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(color_targets[2].0)
                    .subresource_range(color_subr),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(color_targets[3].0)
                    .subresource_range(color_subr),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dep_img)
                    .subresource_range(depth_subr),
            ];
            ctx.device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre_barriers,
            );
            let ri = vk::RenderingInfo::default()
                .render_area(sc[0])
                .layer_count(1)
                .color_attachments(&color_atts)
                .depth_attachment(&depth_att);
            ctx.device.cmd_begin_rendering(cb, &ri);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device
                .cmd_bind_vertex_buffers(cb, 0, &[vram_vb.buf], &[0]);
            ctx.device
                .cmd_bind_index_buffer(cb, vram_ib.buf, 0, vk::IndexType::UINT32);
            for pc in &draw_pcs {
                ctx.device
                    .cmd_push_constants(cb, pl, vk::ShaderStageFlags::VERTEX, 0, pc);
                ctx.device.cmd_draw_indexed(cb, 6, 1, 0, 0, 0);
            }
            ctx.device.cmd_end_rendering(cb);
        })
    };

    for _ in 0..3.min(timed_runs) {
        let _ = run_draw()?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for _ in 0..timed_runs {
        let (g, w) = run_draw()?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    // Readback verification across all 4 color attachments (corner clear + center drawn pixel)
    let bpp_per_att = [4usize, 4, 8, 4];
    let mut rb_bufs = Vec::with_capacity(4);
    for &bpp in &bpp_per_att {
        rb_bufs.push(ctx.alloc_host_buf(
            (W as usize * H as usize * bpp) as u64,
            vk::BufferUsageFlags::TRANSFER_DST,
        )?);
    }
    ctx.submit_sync(|cb| unsafe {
        let to_src = [
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(color_targets[0].0)
                .subresource_range(color_subr),
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(color_targets[1].0)
                .subresource_range(color_subr),
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(color_targets[2].0)
                .subresource_range(color_subr),
            vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(color_targets[3].0)
                .subresource_range(color_subr),
        ];
        ctx.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &to_src,
        );
        let reg = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: W,
                height: H,
                depth: 1,
            })];
        for i in 0..4 {
            ctx.device.cmd_copy_image_to_buffer(
                cb,
                color_targets[i].0,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                rb_bufs[i].buf,
                &reg,
            );
        }
    })?;

    let clear_idx = (4 * W + 4) as usize;
    let center_idx = ((H / 2) * W + (W / 2)) as usize;

    let rb0 = ctx.read_host(&rb_bufs[0], W as usize * H as usize * 4)?;
    let rb1 = ctx.read_host(&rb_bufs[1], W as usize * H as usize * 4)?;
    let rb2 = ctx.read_host(&rb_bufs[2], W as usize * H as usize * 8)?;
    let rb3 = ctx.read_host(&rb_bufs[3], W as usize * H as usize * 4)?;

    let clr0 = &rb0[clear_idx * 4..clear_idx * 4 + 4];
    if clr0[0].abs_diff(13) > 2
        || clr0[1].abs_diff(26) > 2
        || clr0[2].abs_diff(38) > 2
        || clr0[3] < 253
    {
        return Err(format!("W14 att0 clear mismatch at (4,4): got {:?}", clr0));
    }
    let clr1 = &rb1[clear_idx * 4..clear_idx * 4 + 4];
    if clr1[0].abs_diff(128) > 2
        || clr1[1].abs_diff(128) > 2
        || clr1[2] < 253
        || clr1[3] < 253
    {
        return Err(format!("W14 att1 clear mismatch at (4,4): got {:?}", clr1));
    }
    let clr2: [f32; 4] = [
        f16_bits_to_f32(u16::from_le_bytes([rb2[clear_idx * 8], rb2[clear_idx * 8 + 1]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[clear_idx * 8 + 2], rb2[clear_idx * 8 + 3]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[clear_idx * 8 + 4], rb2[clear_idx * 8 + 5]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[clear_idx * 8 + 6], rb2[clear_idx * 8 + 7]])),
    ];
    if (clr2[0] - 0.25).abs() > 0.02
        || (clr2[1] - 0.50).abs() > 0.02
        || (clr2[2] - 0.75).abs() > 0.02
        || (clr2[3] - 1.00).abs() > 0.02
    {
        return Err(format!("W14 att2 fp16 clear mismatch at (4,4): got {:?}", clr2));
    }
    let clr3 = u32::from_le_bytes(rb3[clear_idx * 4..clear_idx * 4 + 4].try_into().unwrap());
    if clr3 != 7 {
        return Err(format!("W14 att3 uint clear mismatch at (4,4): got {}, expected 7", clr3));
    }

    // Center pixel (960, 540): draw 96 has (dx=0, dy=0, z=0.25, id=42), uv ≈ (0.5, 0.5)
    // Att 0: (u=0.5, v=0.5, cx=0.42, 1.0) -> ~(128, 128, 107, 255)
    // Att 1: (0.5, 0.5, 1.0, 1.0) -> ~(128, 128, 255, 255)
    // Att 2: (0.84, 0.75, 0.25, 1.0)
    // Att 3: 42u32
    let pix0 = &rb0[center_idx * 4..center_idx * 4 + 4];
    if pix0[0].abs_diff(128) > 4
        || pix0[1].abs_diff(128) > 4
        || pix0[2].abs_diff(107) > 4
        || pix0[3] < 253
    {
        return Err(format!("W14 att0 draw mismatch at center: got {:?}", pix0));
    }
    let pix1 = &rb1[center_idx * 4..center_idx * 4 + 4];
    if pix1[0].abs_diff(128) > 4
        || pix1[1].abs_diff(128) > 4
        || pix1[2] < 253
        || pix1[3] < 253
    {
        return Err(format!("W14 att1 draw mismatch at center: got {:?}", pix1));
    }
    let pix2: [f32; 4] = [
        f16_bits_to_f32(u16::from_le_bytes([rb2[center_idx * 8], rb2[center_idx * 8 + 1]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[center_idx * 8 + 2], rb2[center_idx * 8 + 3]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[center_idx * 8 + 4], rb2[center_idx * 8 + 5]])),
        f16_bits_to_f32(u16::from_le_bytes([rb2[center_idx * 8 + 6], rb2[center_idx * 8 + 7]])),
    ];
    if (pix2[0] - 0.84).abs() > 0.03
        || (pix2[1] - 0.75).abs() > 0.03
        || (pix2[2] - 0.25).abs() > 0.03
        || (pix2[3] - 1.00).abs() > 0.03
    {
        return Err(format!("W14 att2 fp16 draw mismatch at center: got {:?}", pix2));
    }
    let pix3 = u32::from_le_bytes(rb3[center_idx * 4..center_idx * 4 + 4].try_into().unwrap());
    if pix3 != 42 {
        return Err(format!("W14 att3 uint draw mismatch at center: got {}, expected 42", pix3));
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    println!(
        "W14_DYNAMIC_RENDERING_MRT res={}x{} targets=4+depth draws={} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} PASS",
        W, H, DRAWS, gpu_med, gpu_p95, wall_med, wall_p95
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_image_view(dep_iv, None);
        ctx.device.destroy_image(dep_img, None);
        ctx.device.free_memory(dep_mem, None);
        for (im, mem, iv) in color_targets {
            ctx.device.destroy_image_view(iv, None);
            ctx.device.destroy_image(im, None);
            ctx.device.free_memory(mem, None);
        }
    }
    for b in rb_bufs {
        ctx.free_buf(b);
    }
    ctx.free_buf(vram_ib);
    ctx.free_buf(vram_vb);
    ctx.free_buf(stage_ib);
    ctx.free_buf(stage_vb);
    Ok(())
}

fn spv_w15_gen_verts_cs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let uvec3 = b.type_vector(u32_t, 3);

    let rarr = b.type_runtime_array(f32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([rarr]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let ptr_ssbo_f32 = b.type_pointer(None, StorageClass::StorageBuffer, f32_t);
    let dst_var = b.variable(ptr_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(dst_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(dst_var, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let pc_st = b.type_struct([f32_t]);
    b.decorate(pc_st, Decoration::Block, []);
    b.member_decorate(pc_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let ptr_pc = b.type_pointer(None, StorageClass::PushConstant, pc_st);
    let ptr_pc_f32 = b.type_pointer(None, StorageClass::PushConstant, f32_t);
    let pc_var = b.variable(ptr_pc, None, StorageClass::PushConstant, None);

    let ptr_in_uvec3 = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid_var = b.variable(ptr_in_uvec3, None, StorageClass::Input, None);
    b.decorate(gid_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c_u0 = b.constant_bit32(u32_t, 0);
    let c_u8 = b.constant_bit32(u32_t, 8);
    let c_u24 = b.constant_bit32(u32_t, 24);
    let c_u63 = b.constant_bit32(u32_t, 63);
    let c_f008 = b.constant_bit32(f32_t, 0.08f32.to_bits());
    let c_f01 = b.constant_bit32(f32_t, 0.1f32.to_bits());
    let c_fn08 = b.constant_bit32(f32_t, (-0.8f32).to_bits());
    let c_f025 = b.constant_bit32(f32_t, 0.25f32.to_bits());
    let c_fn025 = b.constant_bit32(f32_t, (-0.25f32).to_bits());
    let c_f080 = b.constant_bit32(f32_t, 0.80f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let gid_v = b.load(uvec3, None, gid_var, None, []).unwrap();
    let gid = b.composite_extract(u32_t, None, gid_v, [0]).unwrap();
    let pb_ptr = b.access_chain(ptr_pc_f32, None, pc_var, [c_u0]).unwrap();
    let phase_b = b.load(f32_t, None, pb_ptr, None, []).unwrap();

    let col_u = b.u_mod(u32_t, None, gid, c_u8).unwrap();
    let row_u = b.u_div(u32_t, None, gid, c_u8).unwrap();
    let col_f = b.convert_u_to_f(f32_t, None, col_u).unwrap();
    let row_f = b.convert_u_to_f(f32_t, None, row_u).unwrap();

    let dx_off = b.f_mul(f32_t, None, col_f, c_f01).unwrap();
    let x0_q = b.f_add(f32_t, None, c_f01, dx_off).unwrap();
    let dy_off = b.f_mul(f32_t, None, row_f, c_f01).unwrap();
    let y0_q = b.f_add(f32_t, None, c_fn08, dy_off).unwrap();
    let x1_q = b.f_add(f32_t, None, x0_q, c_f008).unwrap();
    let y1_q = b.f_add(f32_t, None, y0_q, c_f008).unwrap();

    let is_center = b.i_equal(bool_t, None, gid, c_u63).unwrap();
    let x0 = b.select(f32_t, None, is_center, c_fn025, x0_q).unwrap();
    let y0 = b.select(f32_t, None, is_center, c_fn025, y0_q).unwrap();
    let x1 = b.select(f32_t, None, is_center, c_f025, x1_q).unwrap();
    let y1 = b.select(f32_t, None, is_center, c_f025, y1_q).unwrap();
    let r = b.select(f32_t, None, is_center, c_f080, c_f025).unwrap();

    let base = b.i_mul(u32_t, None, gid, c_u24).unwrap();
    let corners = [
        (x0, y0),
        (x1, y0),
        (x1, y1),
        (x0, y0),
        (x1, y1),
        (x0, y1),
    ];
    for (vi, (vx, vy)) in corners.into_iter().enumerate() {
        let vals = [vx, vy, r, phase_b];
        for (ci, val) in vals.into_iter().enumerate() {
            let slot_u = b.constant_bit32(u32_t, (vi * 4 + ci) as u32);
            let idx = b.i_add(u32_t, None, base, slot_u).unwrap();
            let ptr = b.access_chain(ptr_ssbo_f32, None, dst_var, [c_u0, idx]).unwrap();
            b.store(ptr, val, None, []).unwrap();
        }
    }

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [dst_var, pc_var, gid_var]);
    b.execution_mode(
        m,
        rspirv::spirv::ExecutionMode::LocalSize,
        [COMPUTE_WORKGROUP_SIZE, 1, 1],
    );
    assemble(b)
}

fn spv_w15_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out2 = b.type_pointer(None, StorageClass::Output, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);

    let in_pos = b.variable(p_in2, None, StorageClass::Input, None);
    let in_rb = b.variable(p_in2, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_rb = b.variable(p_out2, None, StorageClass::Output, None);

    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_rb, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_rb, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.load(v2f, None, in_pos, None, []).unwrap();
    let rb = b.load(v2f, None, in_rb, None, []).unwrap();
    let px = b.composite_extract(f32_t, None, p, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p, [1]).unwrap();
    let pos4 = b.composite_construct(v4f, None, [px, py, cf0, cf1]).unwrap();
    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_rb, rb, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, m, "main", [in_pos, in_rb, out_pos, out_rb]);
    assemble(b)
}

fn spv_w15_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_rb = b.variable(p_in2, None, StorageClass::Input, None);
    let out_col = b.variable(p_out4, None, StorageClass::Output, None);
    b.decorate(in_rb, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let rb = b.load(v2f, None, in_rb, None, []).unwrap();
    let r = b.composite_extract(f32_t, None, rb, [0]).unwrap();
    let bv = b.composite_extract(f32_t, None, rb, [1]).unwrap();
    let col = b.composite_construct(v4f, None, [r, cf05, bv, cf1]).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [in_rb, out_col]);
    assemble(b)
}

fn run_compute_to_gfx_sync2(ctx: &VkCtx, timed_runs: usize) -> Result<(), String> {
    if !ctx.has_dynamic_rendering || !ctx.has_synchronization2 {
        return Err(
            "W15 requires Vulkan 1.3 dynamicRendering and synchronization2".into(),
        );
    }
    const W: u32 = W7_WIDTH;
    const H: u32 = W7_HEIGHT;
    const QUADS: u32 = 64;
    const VERTS: u32 = QUADS * 6;
    let vb_bytes = (VERTS as u64) * 16;
    let vram_vbo = ctx.alloc_vram_buf(
        vb_bytes,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::VERTEX_BUFFER,
    )?;

    let img_ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(vk::Format::R8G8B8A8_UNORM)
        .extent(vk::Extent3D {
            width: W,
            height: H,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
    let img = unsafe { ctx.device.create_image(&img_ci, None) }
        .map_err(|e| format!("W15 create_image: {e:?}"))?;
    let req = unsafe { ctx.device.get_image_memory_requirements(img) };
    let mem_idx = find_mem_type(
        &ctx.mem_props,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
        vk::MemoryPropertyFlags::HOST_VISIBLE,
    )
    .ok_or("W15 no DEVICE_LOCAL memory type for image")?;
    let img_mem = unsafe {
        ctx.device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(mem_idx),
            None,
        )
    }
    .map_err(|e| format!("W15 allocate_memory: {e:?}"))?;
    unsafe { ctx.device.bind_image_memory(img, img_mem, 0) }
        .map_err(|e| format!("W15 bind_image_memory: {e:?}"))?;
    let img_iv = unsafe {
        ctx.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    }
    .map_err(|e| format!("W15 create_image_view: {e:?}"))?;

    let cs = ctx.create_shader(&spv_w15_gen_verts_cs())?;
    let vs = ctx.create_shader(&spv_w15_vs())?;
    let fs = ctx.create_shader(&spv_w15_fs())?;

    let cs_bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::COMPUTE)];
    let cs_dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&cs_bindings),
            None,
        )
    }
    .map_err(|e| format!("W15 create_dsl: {e:?}"))?;
    let cs_pc = [vk::PushConstantRange::default()
        .stage_flags(vk::ShaderStageFlags::COMPUTE)
        .offset(0)
        .size(4)];
    let cs_pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&[cs_dsl])
                .push_constant_ranges(&cs_pc),
            None,
        )
    }
    .map_err(|e| format!("W15 create cs_pl: {e:?}"))?;
    let cs_pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs)
                        .name(c"main"),
                )
                .layout(cs_pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("W15 create_compute_pipelines: {e:?}"))?[0];

    let pool_sizes = [vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_BUFFER,
        descriptor_count: 1,
    }];
    let dpool = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&pool_sizes),
            None,
        )
    }
    .map_err(|e| format!("W15 create_dpool: {e:?}"))?;
    let dset = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dpool)
                .set_layouts(&[cs_dsl]),
        )
    }
    .map_err(|e| format!("W15 alloc dset: {e:?}"))?[0];
    let buf_info = [vk::DescriptorBufferInfo::default()
        .buffer(vram_vbo.buf)
        .offset(0)
        .range(vb_bytes)];
    let write_ds = [vk::WriteDescriptorSet::default()
        .dst_set(dset)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .buffer_info(&buf_info)];
    unsafe { ctx.device.update_descriptor_sets(&write_ds, &[]) };

    let gfx_pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("W15 create gfx_pl: {e:?}"))?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let v_bind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(16)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let v_attr = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(8),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&v_bind)
        .vertex_attribute_descriptions(&v_attr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let ds_st = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let color_fmt = [vk::Format::R8G8B8A8_UNORM];
    let mut render_ci = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_fmt);
    let gpci = vk::GraphicsPipelineCreateInfo::default()
        .push_next(&mut render_ci)
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cb_st)
        .dynamic_state(&ds_st)
        .layout(gfx_pl);
    let gfx_pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpci], None)
    }
    .map_err(|(_, e)| format!("W15 create_graphics_pipelines: {e:?}"))?[0];

    let qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("W15 create_query_pool: {e:?}"))?;

    let vp = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: W as f32,
        height: H as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D { width: W, height: H },
    }];
    let color_atts = [vk::RenderingAttachmentInfo::default()
        .image_view(img_iv)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .clear_value(vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.05, 0.10, 0.15, 1.0],
            },
        })];
    let color_subr = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };

    let run_once = |phase_b: f32| -> Result<(f64, f64), String> {
        ctx.submit_timed(qp, |cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cs_pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, cs_pl, 0, &[dset], &[]);
            ctx.device.cmd_push_constants(
                cb,
                cs_pl,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &phase_b.to_le_bytes(),
            );
            ctx.device.cmd_dispatch(cb, 1, 1, 1);

            let buf_b = [vk::BufferMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::VERTEX_ATTRIBUTE_INPUT)
                .dst_access_mask(vk::AccessFlags2::VERTEX_ATTRIBUTE_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(vram_vbo.buf)
                .offset(0)
                .size(vb_bytes)];
            let img_b = [vk::ImageMemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::TOP_OF_PIPE)
                .src_access_mask(vk::AccessFlags2::empty())
                .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(img)
                .subresource_range(color_subr)];
            let dep = vk::DependencyInfo::default()
                .buffer_memory_barriers(&buf_b)
                .image_memory_barriers(&img_b);
            ctx.device.cmd_pipeline_barrier2(cb, &dep);

            let ri = vk::RenderingInfo::default()
                .render_area(sc[0])
                .layer_count(1)
                .color_attachments(&color_atts);
            ctx.device.cmd_begin_rendering(cb, &ri);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gfx_pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device
                .cmd_bind_vertex_buffers(cb, 0, &[vram_vbo.buf], &[0]);
            ctx.device.cmd_draw(cb, VERTS, 1, 0, 0);
            ctx.device.cmd_end_rendering(cb);
        })
    };

    for _ in 0..3.min(timed_runs) {
        let _ = run_once(0.25)?;
    }
    let mut gpu_samples = Vec::with_capacity(timed_runs);
    let mut wall_samples = Vec::with_capacity(timed_runs);
    for idx in 0..timed_runs {
        let phase_b = if idx + 1 == timed_runs { 0.75 } else { 0.25 };
        let (g, w) = run_once(phase_b)?;
        gpu_samples.push(g);
        wall_samples.push(w);
    }

    let rb_buf = ctx.alloc_host_buf((W as usize * H as usize * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST)?;
    ctx.submit_sync(|cb| unsafe {
        let to_src = [vk::ImageMemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .src_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .dst_access_mask(vk::AccessFlags2::TRANSFER_READ)
            .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(img)
            .subresource_range(color_subr)];
        let dep = vk::DependencyInfo::default().image_memory_barriers(&to_src);
        ctx.device.cmd_pipeline_barrier2(cb, &dep);
        let reg = [vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: W,
                height: H,
                depth: 1,
            })];
        ctx.device
            .cmd_copy_image_to_buffer(cb, img, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, rb_buf.buf, &reg);
    })?;

    let rb = ctx.read_host(&rb_buf, W as usize * H as usize * 4)?;
    let clear_idx = 4 * (W as usize) + 4;
    let center_idx = (H as usize / 2) * (W as usize) + (W as usize / 2);
    let clr = &rb[clear_idx * 4..clear_idx * 4 + 4];
    if clr[0].abs_diff(13) > 3
        || clr[1].abs_diff(26) > 3
        || clr[2].abs_diff(38) > 3
        || clr[3] < 253
    {
        return Err(format!("W15 clear mismatch at (4,4): got {:?}", clr));
    }
    let pix = &rb[center_idx * 4..center_idx * 4 + 4];
    if pix[0].abs_diff(204) > 3
        || pix[1].abs_diff(128) > 3
        || pix[2].abs_diff(191) > 3
        || pix[3] < 253
    {
        return Err(format!("W15 compute->gfx sync2 draw mismatch at center: got {:?}", pix));
    }

    let (gpu_med, gpu_p95) = median_and_p95(&mut gpu_samples);
    let (wall_med, wall_p95) = median_and_p95(&mut wall_samples);
    println!(
        "W15_COMPUTE_TO_GFX_SYNC2 res={}x{} quads={} verts={} gpu_med_us={:.2} gpu_p95_us={:.2} wall_med_us={:.1} wall_p95_us={:.1} PASS",
        W, H, QUADS, VERTS, gpu_med, gpu_p95, wall_med, wall_p95
    );

    unsafe {
        ctx.device.destroy_query_pool(qp, None);
        ctx.device.destroy_pipeline(gfx_pipe, None);
        ctx.device.destroy_pipeline_layout(gfx_pl, None);
        ctx.device.destroy_descriptor_pool(dpool, None);
        ctx.device.destroy_pipeline(cs_pipe, None);
        ctx.device.destroy_pipeline_layout(cs_pl, None);
        ctx.device.destroy_descriptor_set_layout(cs_dsl, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_shader_module(cs, None);
        ctx.device.destroy_image_view(img_iv, None);
        ctx.device.destroy_image(img, None);
        ctx.device.free_memory(img_mem, None);
    }
    ctx.free_buf(rb_buf);
    ctx.free_buf(vram_vbo);
    Ok(())
}
