//! End-to-end RDNA4 Vulkan 1.3 + Hardware Ray Tracing gate driving `libatrium_vk_icd.so`
//! directly through its C ABI (`vk_icdGetInstanceProcAddr` loaded via `libloading`,
//! wrapped in `ash::Entry::from_static_fn`, with zero dependency on system `libvulkan.so.1`).
//!
//! Environment:
//! - `ATRIUM_VK_ICD_LIB`: path to `libatrium_vk_icd.so` (or `.dylib` on macOS)
//! - `ATRIUM_VK_ICD_SOCKET`: daemon UNIX socket path (default `/tmp/atrium-gpu.sock`)
//!
//! CLI:
//! - `--only L1` or `--only L1,L3,L6` to run a subset of workloads `L1..L8`

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::path::PathBuf;

use ash::khr::{acceleration_structure, push_descriptor, ray_tracing_pipeline};
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionModel, FunctionControl,
    ImageFormat, ImageOperands, LoopControl, MemoryModel, StorageClass,
};

fn assemble(b: Builder) -> Vec<u8> {
    b.module()
        .assemble()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn find_icd_lib_path() -> PathBuf {
    if let Ok(p) = std::env::var("ATRIUM_VK_ICD_LIB") {
        return PathBuf::from(p);
    }
    let candidates = [
        "/tmp/atrium-build/release/libatrium_vk_icd.so",
        "/tmp/atrium-build/debug/libatrium_vk_icd.so",
        "target/release/libatrium_vk_icd.so",
        "target/debug/libatrium_vk_icd.so",
        "/tmp/atrium-build/release/libatrium_vk_icd.dylib",
        "/tmp/atrium-build/debug/libatrium_vk_icd.dylib",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("libatrium_vk_icd.so")
}

fn parse_only_filter() -> Option<BTreeSet<String>> {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    let mut raw = None;
    while i < args.len() {
        if args[i] == "--only" && i + 1 < args.len() {
            raw = Some(args[i + 1].clone());
            i += 2;
        } else if let Some(val) = args[i].strip_prefix("--only=") {
            raw = Some(val.to_string());
            i += 1;
        } else {
            i += 1;
        }
    }
    raw.map(|s| {
        s.split(',')
            .map(|t| t.trim().to_ascii_uppercase())
            .filter(|t| !t.is_empty())
            .collect()
    })
}

struct VkCtx {
    _lib: libloading::Library,
    _entry: ash::Entry,
    instance: ash::Instance,
    phys: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    cmd_pool: vk::CommandPool,
    accel_ext: acceleration_structure::Device,
    rt_ext: ray_tracing_pipeline::Device,
    push_desc_ext: push_descriptor::Device,
}

impl VkCtx {
    fn new() -> Result<Self, String> {
        let lib_path = find_icd_lib_path();
        // SAFETY: `lib_path` points to `libatrium_vk_icd.{so,dylib}` built for this host.
        let lib = unsafe { libloading::Library::new(&lib_path) }
            .map_err(|e| format!("dlopen {}: {e}", lib_path.display()))?;
        // SAFETY: symbol matches the Vulkan ICD ABI `vk_icdGetInstanceProcAddr`.
        let get_ipa: libloading::Symbol<vk::PFN_vkGetInstanceProcAddr> =
            unsafe { lib.get(b"vk_icdGetInstanceProcAddr\0") }
                .or_else(|_| unsafe { lib.get(b"vkGetInstanceProcAddr\0") })
                .map_err(|e| format!("lookup vk_icdGetInstanceProcAddr: {e}"))?;
        let static_fn = ash::StaticFn {
            get_instance_proc_addr: *get_ipa,
        };
        // SAFETY: `static_fn` borrows `lib`, which is kept alive inside `VkCtx` and dropped last.
        let entry = unsafe { ash::Entry::from_static_fn(static_fn) };

        let app_name = CString::new("loader_rdna4_vulkan13_rt_gate").unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .api_version(vk::API_VERSION_1_3);
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: valid `InstanceCreateInfo`.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|e| format!("vkCreateInstance: {e:?}"))?;

        // SAFETY: live instance.
        let phys_list = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("vkEnumeratePhysicalDevices: {e:?}"))?;
        let phys = phys_list
            .into_iter()
            .next()
            .ok_or("no physical device enumerated (is aqueduct-gpu-host running?)")?;

        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];

        let exts: Vec<*const std::ffi::c_char> = [
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_synchronization2".as_ptr(),
            c"VK_KHR_push_descriptor".as_ptr(),
            c"VK_KHR_buffer_device_address".as_ptr(),
            c"VK_KHR_deferred_host_operations".as_ptr(),
            c"VK_KHR_acceleration_structure".as_ptr(),
            c"VK_KHR_ray_query".as_ptr(),
            c"VK_KHR_ray_tracing_pipeline".as_ptr(),
        ]
        .to_vec();

        let core_feats = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(true)
            .fill_mode_non_solid(true)
            .full_draw_index_uint32(true)
            .independent_blend(true)
            .depth_clamp(true)
            .depth_bias_clamp(true)
            .depth_bounds(true)
            .shader_image_gather_extended(true)
            .image_cube_array(true)
            .fragment_stores_and_atomics(true)
            .shader_storage_image_read_without_format(true)
            .shader_storage_image_write_without_format(true);
        let mut v13_feats = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true)
            .shader_demote_to_helper_invocation(true);
        let mut bda_feats =
            vk::PhysicalDeviceBufferDeviceAddressFeatures::default().buffer_device_address(true);
        let mut as_feats =
            vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default().acceleration_structure(true);
        let mut rq_feats = vk::PhysicalDeviceRayQueryFeaturesKHR::default().ray_query(true);
        let mut rt_feats = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default()
            .ray_tracing_pipeline(true)
            .ray_traversal_primitive_culling(true);

        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_info)
            .enabled_extension_names(&exts)
            .enabled_features(&core_feats)
            .push_next(&mut v13_feats)
            .push_next(&mut bda_feats)
            .push_next(&mut as_feats)
            .push_next(&mut rq_feats)
            .push_next(&mut rt_feats);

        // SAFETY: live physical device and valid `DeviceCreateInfo` pNext chain.
        let device = unsafe { instance.create_device(phys, &dev_info, None) }
            .map_err(|e| format!("vkCreateDevice: {e:?}"))?;
        // SAFETY: queue family 0, index 0.
        let queue = unsafe { device.get_device_queue(0, 0) };
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(0)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: live device.
        let cmd_pool = unsafe { device.create_command_pool(&pool_info, None) }
            .map_err(|e| format!("vkCreateCommandPool: {e:?}"))?;

        let accel_ext = acceleration_structure::Device::new(&instance, &device);
        let rt_ext = ray_tracing_pipeline::Device::new(&instance, &device);
        let push_desc_ext = push_descriptor::Device::new(&instance, &device);

        Ok(Self {
            _lib: lib,
            _entry: entry,
            instance,
            phys,
            device,
            queue,
            cmd_pool,
            accel_ext,
            rt_ext,
            push_desc_ext,
        })
    }

    fn alloc_buffer(
        &self,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory), String> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: live device.
        let buf = unsafe { self.device.create_buffer(&info, None) }
            .map_err(|e| format!("create_buffer: {e:?}"))?;
        let req = unsafe { self.device.get_buffer_memory_requirements(buf) };
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size.max(size))
            .memory_type_index(0);
        let mem = unsafe { self.device.allocate_memory(&alloc_info, None) }
            .map_err(|e| format!("allocate_memory(buf): {e:?}"))?;
        unsafe { self.device.bind_buffer_memory(buf, mem, 0) }
            .map_err(|e| format!("bind_buffer_memory: {e:?}"))?;
        Ok((buf, mem))
    }

    fn upload_buffer(&self, mem: vk::DeviceMemory, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        // SAFETY: host-visible coherent single memory type.
        let ptr = unsafe {
            self.device
                .map_memory(mem, 0, data.len() as u64, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| format!("map_memory: {e:?}"))?;
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len()) };
        unsafe { self.device.unmap_memory(mem) };
        Ok(())
    }

    fn read_buffer(&self, mem: vk::DeviceMemory, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        if len == 0 {
            return Ok(out);
        }
        let range = [vk::MappedMemoryRange::default()
            .memory(mem)
            .offset(0)
            .size(vk::WHOLE_SIZE)];
        let ptr = unsafe {
            self.device
                .map_memory(mem, 0, len as u64, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| format!("map_memory(read): {e:?}"))?;
        unsafe { self.device.invalidate_mapped_memory_ranges(&range) }
            .map_err(|e| format!("invalidate_mapped_memory_ranges: {e:?}"))?;
        unsafe { std::ptr::copy_nonoverlapping(ptr as *const u8, out.as_mut_ptr(), len) };
        unsafe { self.device.unmap_memory(mem) };
        Ok(out)
    }

    fn buffer_va(&self, buf: vk::Buffer) -> u64 {
        let info = vk::BufferDeviceAddressInfo::default().buffer(buf);
        // SAFETY: live device with buffer_device_address enabled.
        unsafe { self.device.get_buffer_device_address(&info) }
    }

    #[allow(clippy::too_many_arguments)]
    fn alloc_image_2d(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        array_layers: u32,
        format: vk::Format,
        usage: vk::ImageUsageFlags,
        flags: vk::ImageCreateFlags,
        view_type: vk::ImageViewType,
        aspect: vk::ImageAspectFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView), String> {
        let info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(mip_levels)
            .array_layers(array_layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(usage);
        let img = unsafe { self.device.create_image(&info, None) }
            .map_err(|e| format!("create_image({format:?}): {e:?}"))?;
        let req = unsafe { self.device.get_image_memory_requirements(img) };
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size.max(4096))
            .memory_type_index(0);
        let mem = unsafe { self.device.allocate_memory(&alloc_info, None) }
            .map_err(|e| format!("allocate_memory(img): {e:?}"))?;
        unsafe { self.device.bind_image_memory(img, mem, 0) }
            .map_err(|e| format!("bind_image_memory: {e:?}"))?;
        let v_info = vk::ImageViewCreateInfo::default()
            .image(img)
            .view_type(view_type)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: aspect,
                base_mip_level: 0,
                level_count: mip_levels,
                base_array_layer: 0,
                layer_count: array_layers,
            });
        let view = unsafe { self.device.create_image_view(&v_info, None) }
            .map_err(|e| format!("create_image_view({view_type:?}): {e:?}"))?;
        Ok((img, mem, view))
    }

    fn create_shader(&self, spv: &[u8]) -> Result<vk::ShaderModule, String> {
        assert_eq!(spv.len() % 4, 0);
        let words: Vec<u32> = spv
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let info = vk::ShaderModuleCreateInfo::default().code(&words);
        unsafe { self.device.create_shader_module(&info, None) }
            .map_err(|e| format!("create_shader_module: {e:?}"))
    }

    fn record_and_submit<F: FnOnce(vk::CommandBuffer)>(&self, rec: F) -> Result<(), String> {
        let alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(self.cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cb = unsafe { self.device.allocate_command_buffers(&alloc) }
            .map_err(|e| format!("allocate_command_buffers: {e:?}"))?[0];
        let beg =
            vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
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

    fn copy_img_to_buf(
        &self,
        img: vk::Image,
        w: u32,
        h: u32,
        aspect: vk::ImageAspectFlags,
        bytes: u64,
    ) -> Result<Vec<u8>, String> {
        let (buf, mem) = self.alloc_buffer(bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
        self.record_and_submit(|cb| {
            let reg = [vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: aspect,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: w,
                    height: h,
                    depth: 1,
                })];
            unsafe {
                self.device.cmd_copy_image_to_buffer(
                    cb,
                    img,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    buf,
                    &reg,
                );
            }
        })?;
        let out = self.read_buffer(mem, bytes as usize)?;
        unsafe {
            self.device.destroy_buffer(buf, None);
            self.device.free_memory(mem, None);
        }
        Ok(out)
    }
}

impl Drop for VkCtx {
    fn drop(&mut self) {
        // SAFETY: destroy handles in reverse creation order before `_lib` unloads.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

// ── SPIR-V builders ────────────────────────────────────────────────────────────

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

fn spv_pos_uv_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let p_in3 = b.type_pointer(None, StorageClass::Input, v3f);
    let p_in2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out4 = b.type_pointer(None, StorageClass::Output, v4f);
    let p_out2 = b.type_pointer(None, StorageClass::Output, v2f);
    let in_pos = b.variable(p_in3, None, StorageClass::Input, None);
    let in_uv = b.variable(p_in2, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out4, None, StorageClass::Output, None);
    let out_uv = b.variable(p_out2, None, StorageClass::Output, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.load(v3f, None, in_pos, None, []).unwrap();
    let x = b.composite_extract(f32_t, None, p, [0]).unwrap();
    let y = b.composite_extract(f32_t, None, p, [1]).unwrap();
    let z = b.composite_extract(f32_t, None, p, [2]).unwrap();
    let pos4 = b.composite_construct(v4f, None, [x, y, z, cf1]).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    b.store(out_pos, pos4, None, []).unwrap();
    b.store(out_uv, uv, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [in_pos, in_uv, out_pos, out_uv],
    );
    assemble(b)
}

fn spv_l3_shadow_array_cube_query_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::ImageQuery);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let i32_t = b.type_int(32, 1);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let v3i = b.type_vector(i32_t, 3);

    // Shadow sampler + 2D depth image (combined image sampler at binding 0)
    let img_shadow = b.type_image(f32_t, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let si_shadow = b.type_sampled_image(img_shadow);
    // 2D Array image at binding 1
    let img_arr = b.type_image(f32_t, Dim::Dim2D, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let si_arr = b.type_sampled_image(img_arr);
    // Cube image at binding 2
    let img_cube = b.type_image(f32_t, Dim::DimCube, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let si_cube = b.type_sampled_image(img_cube);

    let p_si_sh = b.type_pointer(None, StorageClass::UniformConstant, si_shadow);
    let p_si_ar = b.type_pointer(None, StorageClass::UniformConstant, si_arr);
    let p_si_cb = b.type_pointer(None, StorageClass::UniformConstant, si_cube);
    let v_sh = b.variable(p_si_sh, None, StorageClass::UniformConstant, None);
    let v_ar = b.variable(p_si_ar, None, StorageClass::UniformConstant, None);
    let v_cb = b.variable(p_si_cb, None, StorageClass::UniformConstant, None);
    b.decorate(v_sh, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_sh, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_ar, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ar, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(v_cb, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_cb, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_in = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let in_uv = b.variable(p_in, None, StorageClass::Input, None);
    let out_col = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let ci0 = b.constant_bit32(i32_t, 0);
    let ci16 = b.constant_bit32(i32_t, 16);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let arr_coord = b.constant_composite(v3f, [cf05, cf05, cf1]); // layer 1 center
    let cube_pos_x = b.constant_composite(v3f, [cf1, cf0, cf0]); // +X face 0

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let sh = b.load(si_shadow, None, v_sh, None, []).unwrap();
    let ar = b.load(si_arr, None, v_ar, None, []).unwrap();
    let cb = b.load(si_cube, None, v_cb, None, []).unwrap();

    let dref = b
        .image_sample_dref_explicit_lod(
            f32_t,
            None,
            sh,
            uv,
            cf05,
            ImageOperands::LOD,
            [Operand::IdRef(cf0)],
        )
        .unwrap();
    let arr_s = b
        .image_sample_explicit_lod(
            v4f,
            None,
            ar,
            arr_coord,
            ImageOperands::LOD,
            [Operand::IdRef(cf1)],
        )
        .unwrap();
    let arr_r = b.composite_extract(f32_t, None, arr_s, [0]).unwrap();
    let cb_s = b
        .image_sample_explicit_lod(
            v4f,
            None,
            cb,
            cube_pos_x,
            ImageOperands::LOD,
            [Operand::IdRef(cf0)],
        )
        .unwrap();
    let cb_g = b.composite_extract(f32_t, None, cb_s, [1]).unwrap();

    let ar_raw = b.image(img_arr, None, ar).unwrap();
    let qsz = b.image_query_size_lod(v3i, None, ar_raw, ci0).unwrap();
    let qw = b.composite_extract(i32_t, None, qsz, [0]).unwrap();
    let qok = b.i_equal(bool_t, None, qw, ci16).unwrap();
    let q_alpha = b.select(f32_t, None, qok, cf1, cf0).unwrap();

    let out = b
        .composite_construct(v4f, None, [dref, arr_r, cb_g, q_alpha])
        .unwrap();
    b.store(out_col, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [v_sh, v_ar, v_cb, in_uv, out_col],
    );
    assemble(b)
}

fn spv_l4_compute_ubo_ssbo_img() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let v4u = b.type_vector(u32_t, 4);

    // UBO at binding 0: struct { uvec4 val; }
    let ubo_st = b.type_struct([v4u]);
    b.decorate(ubo_st, Decoration::Block, []);
    b.member_decorate(ubo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ubo = b.type_pointer(None, StorageClass::Uniform, ubo_st);
    let p_ubo_v4u = b.type_pointer(None, StorageClass::Uniform, v4u);
    let v_ubo = b.variable(p_ubo, None, StorageClass::Uniform, None);
    b.decorate(v_ubo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ubo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    // SSBO at binding 1: runtime_array<u32>
    let arr = b.type_runtime_array(u32_t);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let ssbo_st = b.type_struct([arr]);
    b.decorate(ssbo_st, Decoration::Block, []);
    b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
    let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(1)]);

    // StorageImage at binding 2: Rgba8
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(2)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c_xor = b.constant_bit32(u32_t, 0x0000_0001);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let green = b.constant_composite(v4f, [cf0, cf1, cf0, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let gy = b.composite_extract(u32_t, None, gid, [1]).unwrap();
    let pu = b.access_chain(p_ubo_v4u, None, v_ubo, [c0]).unwrap();
    let uval = b.load(v4u, None, pu, None, []).unwrap();
    let u0 = b.composite_extract(u32_t, None, uval, [0]).unwrap();
    let out_val = b.bitwise_xor(u32_t, None, u0, c_xor).unwrap();
    let out_val = b.i_add(u32_t, None, out_val, gx).unwrap();
    let ps = b.access_chain(p_ssbo_u32, None, v_ssbo, [c0, gx]).unwrap();
    b.store(ps, out_val, None, []).unwrap();

    let stor = b.load(img_t, None, v_img, None, []).unwrap();
    let ix = b.bitcast(i32_t, None, gx).unwrap();
    let iy = b.bitcast(i32_t, None, gy).unwrap();
    let xy = b.composite_construct(v2i, None, [ix, iy]).unwrap();
    b.image_write(stor, xy, green, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        m,
        "main",
        [v_ubo, v_ssbo, v_img, v_gid],
    );
    b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [8, 1, 1]);
    assemble(b)
}

fn spv_l5_ray_query_comp() -> Vec<u8> {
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
    let p_rq = b.type_pointer(None, StorageClass::Private, rq_t);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_rq = b.variable(p_rq, None, StorageClass::Private, None);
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
    b.loop_merge(lm, lc, LoopControl::MAX_ITERATIONS, [Operand::LiteralBit32(64)])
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
    b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [2, 1, 1]);
    assemble(b)
}

fn spv_rt_raygen(world_span: f32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, v4f);
    let p_lid = b.type_pointer(None, StorageClass::Input, v3u);
    let p_lsz = b.type_pointer(None, StorageClass::Input, v3u);

    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    let v_lid = b.variable(p_lid, None, StorageClass::Input, None);
    let v_lsz = b.variable(p_lsz, None, StorageClass::Input, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_lid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchIdKHR)]);
    b.decorate(v_lsz, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LaunchSizeKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cfn1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
    let c64f = b.constant_bit32(f32_t, 64.0f32.to_bits());
    let c_span = b.constant_bit32(f32_t, world_span.to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 20.0f32.to_bits());
    let dir = b.constant_composite(v3f, [cf0, cf0, cfn1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let stor = b.load(img_t, None, v_img, None, []).unwrap();
    let lid = b.load(v3u, None, v_lid, None, []).unwrap();
    let _lsz = b.load(v3u, None, v_lsz, None, []).unwrap();
    let lx = b.composite_extract(u32_t, None, lid, [0]).unwrap();
    let ly = b.composite_extract(u32_t, None, lid, [1]).unwrap();
    let lxf = b.convert_u_to_f(f32_t, None, lx).unwrap();
    let lyf = b.convert_u_to_f(f32_t, None, ly).unwrap();
    let nx = b.f_div(f32_t, None, lxf, c64f).unwrap();
    let ny = b.f_div(f32_t, None, lyf, c64f).unwrap();
    let wx = b.f_mul(f32_t, None, nx, c_span).unwrap();
    let wy = b.f_mul(f32_t, None, ny, c_span).unwrap();
    let orig = b.composite_construct(v3f, None, [wx, wy, cf1]).unwrap();
    b.trace_ray_khr(accel, c0, cmask, c0, c0, c0, orig, ctmin, dir, ctmax, v_pay)
        .unwrap();
    let col = b.load(v4f, None, v_pay, None, []).unwrap();
    let lxi = b.bitcast(i32_t, None, lx).unwrap();
    let lyi = b.bitcast(i32_t, None, ly).unwrap();
    let ixy = b.composite_construct(v2i, None, [lxi, lyi]).unwrap();
    b.image_write(stor, ixy, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::RayGenerationKHR,
        m,
        "main",
        [v_as, v_img, v_pay, v_lid, v_lsz],
    );
    assemble(b)
}

fn spv_rt_miss_const(rgba: [f32; 4]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    let c = rgba.map(|x| b.constant_bit32(f32_t, x.to_bits()));
    let col = b.constant_composite(v4f, c);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::MissKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_rt_shadow_miss() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, f32_t);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(1)]);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, cf0, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::MissKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_rt_chit_multibounce_shadow() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let bool_t = b.type_bool();
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_inc = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let p_shad = b.type_pointer(None, StorageClass::RayPayloadKHR, f32_t);
    let p_wo = b.type_pointer(None, StorageClass::Input, v3f);
    let p_wd = b.type_pointer(None, StorageClass::Input, v3f);
    let p_ht = b.type_pointer(None, StorageClass::Input, f32_t);

    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_inc = b.variable(p_inc, None, StorageClass::IncomingRayPayloadKHR, None);
    let v_shad = b.variable(p_shad, None, StorageClass::RayPayloadKHR, None);
    let v_wo = b.variable(p_wo, None, StorageClass::Input, None);
    let v_wd = b.variable(p_wd, None, StorageClass::Input, None);
    let v_ht = b.variable(p_ht, None, StorageClass::Input, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_inc, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_shad, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(v_wo, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorldRayOriginKHR)]);
    b.decorate(v_wd, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorldRayDirectionKHR)]);
    b.decorate(v_ht, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::RayTmaxKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c_flags = b.constant_bit32(u32_t, 4 | 8); // TERMINATE_ON_FIRST_HIT | SKIP_CLOSEST_HIT_SHADER
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf01 = b.constant_bit32(f32_t, 0.1f32.to_bits());
    let cf02 = b.constant_bit32(f32_t, 0.2f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let ctmin = b.constant_bit32(f32_t, 0.001f32.to_bits());
    let ctmax = b.constant_bit32(f32_t, 10.0f32.to_bits());
    let dir_x = b.constant_composite(v3f, [cf1, cf0, cf0]);
    let offset_z = b.constant_composite(v3f, [cf0, cf0, cf01]);
    let col_lit = b.constant_composite(v4f, [cf0, cf1, cf0, cf1]);
    let col_shadow = b.constant_composite(v4f, [cf02, cf0, cf0, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    let wo = b.load(v3f, None, v_wo, None, []).unwrap();
    let wd = b.load(v3f, None, v_wd, None, []).unwrap();
    let ht = b.load(f32_t, None, v_ht, None, []).unwrap();
    let step = b.vector_times_scalar(v3f, None, wd, ht).unwrap();
    let hit_p = b.f_add(v3f, None, wo, step).unwrap();
    let s_orig = b.f_add(v3f, None, hit_p, offset_z).unwrap();

    b.store(v_shad, cf1, None, []).unwrap();
    b.trace_ray_khr(accel, c_flags, cmask, c0, c0, c1, s_orig, ctmin, dir_x, ctmax, v_shad)
        .unwrap();
    let shad = b.load(f32_t, None, v_shad, None, []).unwrap();
    let is_shad = b.f_ord_greater_than(bool_t, None, shad, cf05).unwrap();
    let out = b.select(v4f, None, is_shad, col_shadow, col_lit).unwrap();
    b.store(v_inc, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::ClosestHitKHR,
        m,
        "main",
        [v_as, v_inc, v_shad, v_wo, v_wd, v_ht],
    );
    assemble(b)
}

fn spv_rt_chit_const(rgba: [f32; 4]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 5);
    b.extension("SPV_KHR_ray_tracing");
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_pay = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let v_pay = b.variable(p_pay, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);
    let c = rgba.map(|x| b.constant_bit32(f32_t, x.to_bits()));
    let col = b.constant_composite(v4f, c);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_pay, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_mrt_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_in = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let v_in = b.variable(p_in, None, StorageClass::Input, None);
    let out0 = b.variable(p_out, None, StorageClass::Output, None);
    let out1 = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_in, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out0, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out1, Decoration::Location, [Operand::LiteralBit32(1)]);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let yellow = b.constant_composite(v4f, [cf1, cf1, cf0, cf1]);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let c = b.load(v4f, None, v_in, None, []).unwrap();
    b.store(out0, c, None, []).unwrap();
    b.store(out1, yellow, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_in, out0, out1]);
    assemble(b)
}

// ── Acceleration structure helpers ─────────────────────────────────────────────

struct AsObj {
    as_handle: vk::AccelerationStructureKHR,
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    va: u64,
}

fn build_triangle_blas(
    ctx: &VkCtx,
    tris: &[[[f32; 3]; 3]],
    flags: vk::BuildAccelerationStructureFlagsKHR,
) -> Result<(AsObj, vk::Buffer, vk::DeviceMemory), String> {
    let mut vbytes = Vec::with_capacity(tris.len() * 36);
    for tri in tris {
        for v in tri {
            for f in v {
                vbytes.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
    let (vb, vmem) = ctx.alloc_buffer(
        vbytes.len().max(256) as u64,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.upload_buffer(vmem, &vbytes)?;
    let vva = ctx.buffer_va(vb);

    let geom = [vk::AccelerationStructureGeometryKHR {
        geometry_type: vk::GeometryTypeKHR::TRIANGLES,
        flags: vk::GeometryFlagsKHR::OPAQUE,
        geometry: vk::AccelerationStructureGeometryDataKHR {
            triangles: vk::AccelerationStructureGeometryTrianglesDataKHR::default()
                .vertex_format(vk::Format::R32G32B32_SFLOAT)
                .vertex_data(vk::DeviceOrHostAddressConstKHR { device_address: vva })
                .vertex_stride(12)
                .max_vertex((tris.len() * 3).saturating_sub(1) as u32)
                .index_type(vk::IndexType::NONE_KHR),
        },
        ..Default::default()
    }];
    let prim_counts = [tris.len() as u32];
    let build_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL)
        .flags(flags)
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .geometries(&geom);
    let mut sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
    unsafe {
        ctx.accel_ext.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE,
            &build_info,
            &prim_counts,
            &mut sizes,
        );
    }

    let (as_buf, as_mem) = ctx.alloc_buffer(
        sizes.acceleration_structure_size,
        vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
            | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let (scratch_buf, scratch_mem) = ctx.alloc_buffer(
        sizes.build_scratch_size.max(4096),
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let scratch_va = ctx.buffer_va(scratch_buf);

    let as_ci = vk::AccelerationStructureCreateInfoKHR::default()
        .buffer(as_buf)
        .size(sizes.acceleration_structure_size)
        .ty(vk::AccelerationStructureTypeKHR::BOTTOM_LEVEL);
    let as_handle = unsafe { ctx.accel_ext.create_acceleration_structure(&as_ci, None) }
        .map_err(|e| format!("create_as(BLAS): {e:?}"))?;

    let mut build_cmd = build_info;
    build_cmd.dst_acceleration_structure = as_handle;
    build_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
        device_address: scratch_va,
    };
    let ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
        primitive_count: tris.len() as u32,
        ..Default::default()
    }];
    ctx.record_and_submit(|cb| unsafe {
        ctx.accel_ext
            .cmd_build_acceleration_structures(cb, &[build_cmd], &[&ranges[..]]);
    })?;
    let va = unsafe {
        ctx.accel_ext.get_acceleration_structure_device_address(
            &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                .acceleration_structure(as_handle),
        )
    };
    unsafe {
        ctx.device.destroy_buffer(scratch_buf, None);
        ctx.device.free_memory(scratch_mem, None);
    }
    Ok((
        AsObj {
            as_handle,
            buf: as_buf,
            mem: as_mem,
            va,
        },
        vb,
        vmem,
    ))
}

fn encode_vk_instance(xform: [[f32; 4]; 3], blas_va: u64, custom_index: u32) -> [u8; 64] {
    let mut out = [0u8; 64];
    let mut o = 0;
    for row in xform {
        for f in row {
            out[o..o + 4].copy_from_slice(&f.to_le_bytes());
            o += 4;
        }
    }
    let custom_mask = (custom_index & 0x00ff_ffff) | (0xffu32 << 24);
    out[48..52].copy_from_slice(&custom_mask.to_le_bytes());
    let sbt_flags = 0u32;
    out[52..56].copy_from_slice(&sbt_flags.to_le_bytes());
    out[56..64].copy_from_slice(&blas_va.to_le_bytes());
    out
}

fn build_or_update_tlas(
    ctx: &VkCtx,
    instances: &[([[f32; 4]; 3], u64, u32)],
    flags: vk::BuildAccelerationStructureFlagsKHR,
    existing: Option<(&AsObj, vk::Buffer, vk::DeviceMemory)>,
) -> Result<(AsObj, vk::Buffer, vk::DeviceMemory), String> {
    let mut inst_bytes = Vec::with_capacity(instances.len() * 64);
    for &(xf, va, cid) in instances {
        inst_bytes.extend_from_slice(&encode_vk_instance(xf, va, cid));
    }

    let (ib, imem, as_obj) = if let Some((prev_as, prev_ib, prev_imem)) = existing {
        ctx.upload_buffer(prev_imem, &inst_bytes)?;
        (prev_ib, prev_imem, Some(prev_as))
    } else {
        let (ib, imem) = ctx.alloc_buffer(
            inst_bytes.len().max(256) as u64,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        ctx.upload_buffer(imem, &inst_bytes)?;
        (ib, imem, None)
    };
    let iva = ctx.buffer_va(ib);

    let geom = [vk::AccelerationStructureGeometryKHR {
        geometry_type: vk::GeometryTypeKHR::INSTANCES,
        geometry: vk::AccelerationStructureGeometryDataKHR {
            instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                .array_of_pointers(false)
                .data(vk::DeviceOrHostAddressConstKHR { device_address: iva }),
        },
        ..Default::default()
    }];
    let mode = if as_obj.is_some() {
        vk::BuildAccelerationStructureModeKHR::UPDATE
    } else {
        vk::BuildAccelerationStructureModeKHR::BUILD
    };
    let build_info = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
        .flags(flags)
        .mode(mode)
        .geometries(&geom);
    let prim_counts = [instances.len() as u32];
    let mut sizes = vk::AccelerationStructureBuildSizesInfoKHR::default();
    unsafe {
        ctx.accel_ext.get_acceleration_structure_build_sizes(
            vk::AccelerationStructureBuildTypeKHR::DEVICE,
            &build_info,
            &prim_counts,
            &mut sizes,
        );
    }

    let (owned_as, target_handle) = if let Some(prev) = as_obj {
        (None, prev.as_handle)
    } else {
        let (as_buf, as_mem) = ctx.alloc_buffer(
            sizes.acceleration_structure_size,
            vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
        )?;
        let as_ci = vk::AccelerationStructureCreateInfoKHR::default()
            .buffer(as_buf)
            .size(sizes.acceleration_structure_size)
            .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL);
        let h = unsafe { ctx.accel_ext.create_acceleration_structure(&as_ci, None) }
            .map_err(|e| format!("create_as(TLAS): {e:?}"))?;
        let va = unsafe {
            ctx.accel_ext.get_acceleration_structure_device_address(
                &vk::AccelerationStructureDeviceAddressInfoKHR::default()
                    .acceleration_structure(h),
            )
        };
        (
            Some(AsObj {
                as_handle: h,
                buf: as_buf,
                mem: as_mem,
                va,
            }),
            h,
        )
    };

    let scratch_sz = if as_obj.is_some() {
        sizes.update_scratch_size
    } else {
        sizes.build_scratch_size
    }
    .max(4096);
    let (scratch_buf, scratch_mem) = ctx.alloc_buffer(
        scratch_sz,
        vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    let mut build_cmd = build_info;
    if as_obj.is_some() {
        build_cmd.src_acceleration_structure = target_handle;
    }
    build_cmd.dst_acceleration_structure = target_handle;
    build_cmd.scratch_data = vk::DeviceOrHostAddressKHR {
        device_address: ctx.buffer_va(scratch_buf),
    };
    let ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
        primitive_count: instances.len() as u32,
        ..Default::default()
    }];
    ctx.record_and_submit(|cb| unsafe {
        ctx.accel_ext
            .cmd_build_acceleration_structures(cb, &[build_cmd], &[&ranges[..]]);
    })?;
    unsafe {
        ctx.device.destroy_buffer(scratch_buf, None);
        ctx.device.free_memory(scratch_mem, None);
    }

    let final_as = match owned_as {
        Some(a) => a,
        None => {
            let prev = as_obj.unwrap();
            AsObj {
                as_handle: prev.as_handle,
                buf: prev.buf,
                mem: prev.mem,
                va: prev.va,
            }
        }
    };
    Ok((final_as, ib, imem))
}

// ── Workloads L1..L8 ───────────────────────────────────────────────────────────

fn run_l1(ctx: &VkCtx) -> Result<(), String> {
    let mut rt_props = vk::PhysicalDeviceRayTracingPipelinePropertiesKHR::default();
    let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut rt_props);
    unsafe { ctx.instance.get_physical_device_properties2(ctx.phys, &mut p2) };
    let props = p2.properties;
    let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy();
    if !name.contains("amd:4609") {
        return Err(format!("L1: unexpected device_name '{name}' (expected amd:4609)"));
    }
    if props.api_version < vk::API_VERSION_1_3 {
        return Err(format!("L1: api_version {:#x} < 1.3", props.api_version));
    }
    if props.limits.max_sampler_anisotropy < 16.0 {
        return Err(format!(
            "L1: max_sampler_anisotropy {} < 16.0",
            props.limits.max_sampler_anisotropy
        ));
    }
    if rt_props.shader_group_handle_size != 32 || rt_props.max_ray_recursion_depth < 2 {
        return Err(format!(
            "L1: RT props invalid: handle_size={}, recursion={}",
            rt_props.shader_group_handle_size, rt_props.max_ray_recursion_depth
        ));
    }

    let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut bda = vk::PhysicalDeviceBufferDeviceAddressFeatures::default();
    let mut rq = vk::PhysicalDeviceRayQueryFeaturesKHR::default();
    let mut rt = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default();
    let mut f2 = vk::PhysicalDeviceFeatures2::default()
        .push_next(&mut v13)
        .push_next(&mut bda)
        .push_next(&mut rq)
        .push_next(&mut rt);
    unsafe { ctx.instance.get_physical_device_features2(ctx.phys, &mut f2) };
    if f2.features.sampler_anisotropy == 0
        || f2.features.fill_mode_non_solid == 0
        || v13.dynamic_rendering == 0
        || v13.synchronization2 == 0
        || bda.buffer_device_address == 0
        || rq.ray_query == 0
        || rt.ray_tracing_pipeline == 0
    {
        return Err("L1: missing required Vulkan 1.3 / RT / core capability bit".into());
    }

    for fmt in [
        vk::Format::R8_UNORM,
        vk::Format::R8G8_UNORM,
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::A2B10G10R10_UNORM_PACK32,
        vk::Format::D16_UNORM,
        vk::Format::D32_SFLOAT,
    ] {
        let fp = unsafe { ctx.instance.get_physical_device_format_properties(ctx.phys, fmt) };
        if fp.optimal_tiling_features.is_empty() {
            return Err(format!("L1: format {fmt:?} has empty optimal_tiling_features"));
        }
    }
    let img_fp = unsafe {
        ctx.instance.get_physical_device_image_format_properties(
            ctx.phys,
            vk::Format::R8G8B8A8_UNORM,
            vk::ImageType::TYPE_2D,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            vk::ImageCreateFlags::CUBE_COMPATIBLE,
        )
    }
    .map_err(|e| format!("L1: cube image format properties failed: {e:?}"))?;
    if img_fp.max_mip_levels < 14 || img_fp.max_array_layers < 256 {
        return Err("L1: mip/array limits too small".into());
    }
    Ok(())
}

fn run_l2(ctx: &VkCtx) -> Result<(), String> {
    const W: u32 = 32;
    const H: u32 = 32;
    // TriangleFan 4 vertices with packed A2B10G10R10_UNORM color attribute
    let pack10 = |r: u32, g: u32, b: u32, a: u32| -> u32 {
        (r & 0x3ff) | ((g & 0x3ff) << 10) | ((b & 0x3ff) << 20) | ((a & 0x3) << 30)
    };
    let semi_red = pack10(1023, 0, 0, 2); // alpha ~= 0.67
    let mut vbytes = Vec::new();
    for (x, y, z) in [
        (-1.0f32, -1.0f32, 0.5f32),
        (1.0f32, -1.0f32, 0.5f32),
        (1.0f32, 1.0f32, 0.5f32),
        (-1.0f32, 1.0f32, 0.5f32),
    ] {
        vbytes.extend_from_slice(&x.to_le_bytes());
        vbytes.extend_from_slice(&y.to_le_bytes());
        vbytes.extend_from_slice(&z.to_le_bytes());
        vbytes.extend_from_slice(&semi_red.to_le_bytes());
    }
    let ibytes: Vec<u8> = [0u16, 1, 2, 3].into_iter().flat_map(u16::to_le_bytes).collect();
    let (vb, vmem) = ctx.alloc_buffer(
        vbytes.len() as u64,
        vk::BufferUsageFlags::VERTEX_BUFFER,
    )?;
    ctx.upload_buffer(vmem, &vbytes)?;
    let (ib, imem) = ctx.alloc_buffer(
        ibytes.len() as u64,
        vk::BufferUsageFlags::INDEX_BUFFER,
    )?;
    ctx.upload_buffer(imem, &ibytes)?;

    let vs_mod = ctx.create_shader(&spv_pos_col_vs())?;
    let fs_mod = ctx.create_shader(&spv_col_fs())?;
    let layout = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L2 pipeline_layout: {e:?}"))?;

    let (d16_img, d16_mem, d16_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::D16_UNORM,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH,
    )?;

    for (fmt, clear_rgba, bpp, check) in [
        (
            vk::Format::R8_UNORM,
            [0.0f32, 0.0, 0.0, 1.0],
            1usize,
            Box::new(|px: &[u8]| px[0] > 140) as Box<dyn Fn(&[u8]) -> bool>,
        ),
        (
            vk::Format::R8G8_UNORM,
            [0.0f32, 1.0, 0.0, 1.0],
            2usize,
            Box::new(|px: &[u8]| px[0] > 140 && px[1] > 60),
        ),
        (
            vk::Format::B8G8R8A8_SRGB,
            [0.0f32, 0.0, 1.0, 1.0],
            4usize,
            Box::new(|px: &[u8]| px[0] > 40 && px[2] > 100), // BGRA: B=px[0], R=px[2]
        ),
    ] {
        let (img, mem, view) = ctx.alloc_image_2d(
            W,
            H,
            1,
            1,
            fmt,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ImageCreateFlags::empty(),
            vk::ImageViewType::TYPE_2D,
            vk::ImageAspectFlags::COLOR,
        )?;
        let atts = [
            vk::AttachmentDescription::default()
                .format(fmt)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
            vk::AttachmentDescription::default()
                .format(vk::Format::D16_UNORM)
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
        let sub = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&col_ref)
            .depth_stencil_attachment(&dep_ref)];
        let rp = unsafe {
            ctx.device.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&atts)
                    .subpasses(&sub),
                None,
            )
        }
        .map_err(|e| format!("L2 render_pass: {e:?}"))?;
        let fb_views = [view, d16_view];
        let fb = unsafe {
            ctx.device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(rp)
                    .attachments(&fb_views)
                    .width(W)
                    .height(H)
                    .layers(1),
                None,
            )
        }
        .map_err(|e| format!("L2 framebuffer: {e:?}"))?;

        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs_mod)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs_mod)
                .name(c"main"),
        ];
        let vbind = [vk::VertexInputBindingDescription::default()
            .binding(0)
            .stride(16)
            .input_rate(vk::VertexInputRate::VERTEX)];
        let vattr = [
            vk::VertexInputAttributeDescription::default()
                .location(0)
                .binding(0)
                .format(vk::Format::R32G32B32_SFLOAT)
                .offset(0),
            vk::VertexInputAttributeDescription::default()
                .location(1)
                .binding(0)
                .format(vk::Format::A2B10G10R10_UNORM_PACK32)
                .offset(12),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&vbind)
            .vertex_attribute_descriptions(&vattr);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_FAN);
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
        let ba = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ZERO)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
        let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
            .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
        let pci = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp_st)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .depth_stencil_state(&ds)
            .color_blend_state(&cb_st)
            .dynamic_state(&dyn_st)
            .layout(layout)
            .render_pass(rp)
            .subpass(0)];
        let pipe = unsafe {
            ctx.device
                .create_graphics_pipelines(vk::PipelineCache::null(), &pci, None)
        }
        .map_err(|e| format!("L2 create_graphics_pipelines: {e:?}"))?[0];

        let clears = [
            vk::ClearValue {
                color: vk::ClearColorValue { float32: clear_rgba },
            },
            vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            },
        ];
        ctx.record_and_submit(|cb| unsafe {
            let rpb = vk::RenderPassBeginInfo::default()
                .render_pass(rp)
                .framebuffer(fb)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: W, height: H },
                })
                .clear_values(&clears);
            ctx.device
                .cmd_begin_render_pass(cb, &rpb, vk::SubpassContents::INLINE);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(
                cb,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: W as f32,
                    height: H as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            ctx.device.cmd_set_scissor(
                cb,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: W, height: H },
                }],
            );
            ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            ctx.device
                .cmd_bind_index_buffer(cb, ib, 0, vk::IndexType::UINT16);
            ctx.device.cmd_draw_indexed(cb, 4, 1, 0, 0, 0);
            ctx.device.cmd_end_render_pass(cb);
        })?;

        let raw = ctx.copy_img_to_buf(
            img,
            W,
            H,
            vk::ImageAspectFlags::COLOR,
            u64::from(W * H) * bpp as u64,
        )?;
        let mid = ((H as usize / 2) * W as usize + (W as usize / 2)) * bpp;
        if !check(&raw[mid..mid + bpp]) {
            let nonzero_pixels = raw
                .chunks_exact(bpp)
                .filter(|px| px.iter().any(|&b| b != 0))
                .count();
            return Err(format!(
                "L2 ({fmt:?}) unexpected center pixel {:?} (corner={:?}, nonzero_pixels={nonzero_pixels}/{})",
                &raw[mid..mid + bpp],
                &raw[0..bpp],
                W * H,
            ));
        }

        unsafe {
            ctx.device.destroy_pipeline(pipe, None);
            ctx.device.destroy_framebuffer(fb, None);
            ctx.device.destroy_render_pass(rp, None);
            ctx.device.destroy_image_view(view, None);
            ctx.device.destroy_image(img, None);
            ctx.device.free_memory(mem, None);
        }
    }

    unsafe {
        ctx.device.destroy_image_view(d16_view, None);
        ctx.device.destroy_image(d16_img, None);
        ctx.device.free_memory(d16_mem, None);
        ctx.device.destroy_pipeline_layout(layout, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_buffer(vb, None);
        ctx.device.free_memory(vmem, None);
        ctx.device.destroy_buffer(ib, None);
        ctx.device.free_memory(imem, None);
    }
    Ok(())
}

fn run_l3(ctx: &VkCtx) -> Result<(), String> {
    // 1. Render depth shadow pass into 64x64 D32_SFLOAT (left half z=0.25)
    const SW: u32 = 64;
    const SH: u32 = 64;
    let (sh_img, sh_mem, sh_view) = ctx.alloc_image_2d(
        SW,
        SH,
        1,
        1,
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH,
    )?;
    // Blocker covers left half x in [-1, 0], y in [-1, 1], z = 0.25
    let mut sh_vb = Vec::new();
    for (x, y, z) in [
        (-1.0f32, -1.0, 0.25),
        (0.0, -1.0, 0.25),
        (0.0, 1.0, 0.25),
        (-1.0, -1.0, 0.25),
        (0.0, 1.0, 0.25),
        (-1.0, 1.0, 0.25),
    ] {
        for f in [x, y, z, 1.0, 1.0, 1.0, 1.0] {
            sh_vb.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (svb, svmem) = ctx.alloc_buffer(sh_vb.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(svmem, &sh_vb)?;

    let vs_pos_col = ctx.create_shader(&spv_pos_col_vs())?;
    let fs_col = ctx.create_shader(&spv_col_fs())?;
    let empty_layout = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L3 empty layout: {e:?}"))?;

    let vbind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(28)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let vattr = [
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
        .vertex_binding_descriptions(&vbind)
        .vertex_attribute_descriptions(&vattr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds_write = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS);
    let cb_st_0 = vk::PipelineColorBlendStateCreateInfo::default();
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let sh_fmt = [vk::Format::D32_SFLOAT];
    let mut rend_sh = vk::PipelineRenderingCreateInfo::default()
        .depth_attachment_format(sh_fmt[0]);
    let stages_depth = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs_pos_col)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs_col)
            .name(c"main"),
    ];
    let sh_pipe = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .push_next(&mut rend_sh)
                .stages(&stages_depth)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp_st)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds_write)
                .color_blend_state(&cb_st_0)
                .dynamic_state(&dyn_st)
                .layout(empty_layout)],
            None,
        )
    }
    .map_err(|e| format!("L3 depth pipe: {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        let d_att = vk::RenderingAttachmentInfo::default()
            .image_view(sh_view)
            .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            });
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: SW,
                    height: SH,
                },
            })
            .layer_count(1)
            .depth_attachment(&d_att);
        ctx.device.cmd_begin_rendering(cb, &ri);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, sh_pipe);
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: SW as f32,
                height: SH as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: SW,
                    height: SH,
                },
            }],
        );
        ctx.device.cmd_bind_vertex_buffers(cb, 0, &[svb], &[0]);
        ctx.device.cmd_draw(cb, 6, 1, 0, 0);
        ctx.device.cmd_end_rendering(cb);
    })?;

    // 2. Multi-mip 2D array (16x16, 4 mips, 2 layers) + Cube (16x16, 6 faces)
    let (arr_img, arr_mem, arr_view) = ctx.alloc_image_2d(
        16,
        16,
        4,
        2,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D_ARRAY,
        vk::ImageAspectFlags::COLOR,
    )?;
    // Upload mip 1 (8x8) of layer 1 = red [255, 0, 0, 255]
    let arr_mip1_pixels: Vec<u8> = [255u8, 0, 0, 255].repeat(8 * 8);
    let (arr_up, arr_up_mem) =
        ctx.alloc_buffer(arr_mip1_pixels.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.upload_buffer(arr_up_mem, &arr_mip1_pixels)?;

    let (cube_img, cube_mem, cube_view) = ctx.alloc_image_2d(
        16,
        16,
        1,
        6,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::CUBE_COMPATIBLE,
        vk::ImageViewType::CUBE,
        vk::ImageAspectFlags::COLOR,
    )?;
    // Upload +X (layer 0) = green [0, 255, 0, 255]
    let cube_pos_x: Vec<u8> = [0u8, 255, 0, 255].repeat(16 * 16);
    let (cube_up, cube_up_mem) =
        ctx.alloc_buffer(cube_pos_x.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    ctx.upload_buffer(cube_up_mem, &cube_pos_x)?;

    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_copy_buffer_to_image(
            cb,
            arr_up,
            arr_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 1,
                    base_array_layer: 1,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: 8,
                    height: 8,
                    depth: 1,
                })],
        );
        ctx.device.cmd_copy_buffer_to_image(
            cb,
            cube_up,
            cube_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: 16,
                    height: 16,
                    depth: 1,
                })],
        );
    })?;

    // 3. Samplers: comparison sampler + anisotropic regular sampler
    let sh_samp = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .anisotropy_enable(true)
                .max_anisotropy(4.0)
                .compare_enable(true)
                .compare_op(vk::CompareOp::LESS)
                .max_lod(0.0),
            None,
        )
    }
    .map_err(|e| format!("L3 shadow sampler: {e:?}"))?;
    let tex_samp = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .max_lod(4.0),
            None,
        )
    }
    .map_err(|e| format!("L3 tex sampler: {e:?}"))?;

    // 4. Sample shadow + 2DArray + Cube + ImageQuerySize into 64x64 RGBA8 output
    let (out_img, out_mem, out_view) = ctx.alloc_image_2d(
        SW,
        SH,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let bindings = [0u32, 1, 2].map(|b| {
        vk::DescriptorSetLayoutBinding::default()
            .binding(b)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
    });
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L3 dsl: {e:?}"))?;
    let dsls = [dsl];
    let pipe_layout = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls),
            None,
        )
    }
    .map_err(|e| format!("L3 pipe_layout: {e:?}"))?;

    let vs_uv = ctx.create_shader(&spv_pos_uv_vs())?;
    let fs_l3 = ctx.create_shader(&spv_l3_shadow_array_cube_query_fs())?;
    let vbind2 = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(20)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let vattr2 = [
        vk::VertexInputAttributeDescription::default()
            .location(0)
            .binding(0)
            .format(vk::Format::R32G32B32_SFLOAT)
            .offset(0),
        vk::VertexInputAttributeDescription::default()
            .location(1)
            .binding(0)
            .format(vk::Format::R32G32_SFLOAT)
            .offset(12),
    ];
    let vi2 = vk::PipelineVertexInputStateCreateInfo::default()
        .vertex_binding_descriptions(&vbind2)
        .vertex_attribute_descriptions(&vattr2);
    let ba2 = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb2 = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba2);
    let ds_off = vk::PipelineDepthStencilStateCreateInfo::default();
    let col_fmt = [vk::Format::R8G8B8A8_UNORM];
    let mut rend_out = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&col_fmt);
    let stages_l3 = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs_uv)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs_l3)
            .name(c"main"),
    ];
    let l3_pipe = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .push_next(&mut rend_out)
                .stages(&stages_l3)
                .vertex_input_state(&vi2)
                .input_assembly_state(&ia)
                .viewport_state(&vp_st)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds_off)
                .color_blend_state(&cb2)
                .dynamic_state(&dyn_st)
                .layout(pipe_layout)],
            None,
        )
    }
    .map_err(|e| format!("L3 sample pipe: {e:?}"))?[0];

    let mut q_vb = Vec::new();
    for (x, y, u, v) in [
        (-1.0f32, -1.0, 0.0, 0.0),
        (1.0, -1.0, 1.0, 0.0),
        (1.0, 1.0, 1.0, 1.0),
        (-1.0, -1.0, 0.0, 0.0),
        (1.0, 1.0, 1.0, 1.0),
        (-1.0, 1.0, 0.0, 1.0),
    ] {
        for f in [x, y, 0.0, u, v] {
            q_vb.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (qvb, qvmem) = ctx.alloc_buffer(q_vb.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(qvmem, &q_vb)?;

    ctx.record_and_submit(|cb| unsafe {
        let c_att = [vk::RenderingAttachmentInfo::default()
            .image_view(out_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 0.0],
                },
            })];
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: SW,
                    height: SH,
                },
            })
            .layer_count(1)
            .color_attachments(&c_att);
        ctx.device.cmd_begin_rendering(cb, &ri);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, l3_pipe);
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: SW as f32,
                height: SH as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: SW,
                    height: SH,
                },
            }],
        );
        let ii0 = [vk::DescriptorImageInfo::default()
            .sampler(sh_samp)
            .image_view(sh_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let ii1 = [vk::DescriptorImageInfo::default()
            .sampler(tex_samp)
            .image_view(arr_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let ii2 = [vk::DescriptorImageInfo::default()
            .sampler(tex_samp)
            .image_view(cube_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii0),
            vk::WriteDescriptorSet::default()
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii1),
            vk::WriteDescriptorSet::default()
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii2),
        ];
        ctx.push_desc_ext.cmd_push_descriptor_set(
            cb,
            vk::PipelineBindPoint::GRAPHICS,
            pipe_layout,
            0,
            &writes,
        );
        ctx.device.cmd_bind_vertex_buffers(cb, 0, &[qvb], &[0]);
        ctx.device.cmd_draw(cb, 6, 1, 0, 0);
        ctx.device.cmd_end_rendering(cb);
    })?;

    let raw = ctx.copy_img_to_buf(
        out_img,
        SW,
        SH,
        vk::ImageAspectFlags::COLOR,
        u64::from(SW * SH * 4),
    )?;
    let left = ((32 * SW + 16) * 4) as usize;
    let right = ((32 * SW + 48) * 4) as usize;
    let lp = &raw[left..left + 4];
    let rp = &raw[right..right + 4];
    // Vulkan VK_COMPARE_OP_LESS compares D_ref < D_tex:
    // Left half blocker depth=0.25 < dref=0.5 -> 0.5 < 0.25 is false -> R=0;
    // Right half clear depth=1.0 -> 0.5 < 1.0 is true -> R=255.
    // G=255 (2DArray layer 1 mip 1 red), B=255 (Cube +X green), A=255 (ImageQuerySizeLod == 16).
    if lp != [0, 255, 255, 255] || rp != [255, 255, 255, 255] {
        let depth_diag = ctx
            .copy_img_to_buf(
                sh_img,
                SW,
                SH,
                vk::ImageAspectFlags::DEPTH,
                u64::from(SW * SH * 4),
            )
            .map(|d| {
                let rd = |x: usize, y: usize| -> f32 {
                    let o = (y * SW as usize + x) * 4;
                    f32::from_le_bytes([d[o], d[o + 1], d[o + 2], d[o + 3]])
                };
                format!("depth_left={}, depth_right={}", rd(16, 32), rd(48, 32))
            })
            .unwrap_or_else(|e| format!("depth readback err: {e}"));
        return Err(format!(
            "L3 unexpected shadow/array/cube/query pixels left={lp:?} right={rp:?} ({depth_diag})"
        ));
    }

    let _ = sh_fmt.len();
    unsafe {
        ctx.device.destroy_pipeline(sh_pipe, None);
        ctx.device.destroy_pipeline(l3_pipe, None);
        ctx.device.destroy_pipeline_layout(pipe_layout, None);
        ctx.device.destroy_pipeline_layout(empty_layout, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_sampler(sh_samp, None);
        ctx.device.destroy_sampler(tex_samp, None);
        ctx.device.destroy_shader_module(vs_pos_col, None);
        ctx.device.destroy_shader_module(fs_col, None);
        ctx.device.destroy_shader_module(vs_uv, None);
        ctx.device.destroy_shader_module(fs_l3, None);
        for (i, m, v) in [
            (sh_img, sh_mem, sh_view),
            (arr_img, arr_mem, arr_view),
            (cube_img, cube_mem, cube_view),
            (out_img, out_mem, out_view),
        ] {
            ctx.device.destroy_image_view(v, None);
            ctx.device.destroy_image(i, None);
            ctx.device.free_memory(m, None);
        }
        for (b, m) in [
            (svb, svmem),
            (qvb, qvmem),
            (arr_up, arr_up_mem),
            (cube_up, cube_up_mem),
        ] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

fn run_l4(ctx: &VkCtx) -> Result<(), String> {
    let (src_b, src_m) = ctx.alloc_buffer(
        256,
        vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let (ubo_b, ubo_m) = ctx.alloc_buffer(
        256,
        vk::BufferUsageFlags::UNIFORM_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
    )?;
    let (ssbo_b, ssbo_m) = ctx.alloc_buffer(256, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (img, imem, iview) = ctx.alloc_image_2d(
        8,
        1,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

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
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L4 dsl: {e:?}"))?;
    let dsls = [dsl];
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls),
            None,
        )
    }
    .map_err(|e| format!("L4 pl: {e:?}"))?;
    let cs_mod = ctx.create_shader(&spv_l4_compute_ubo_ssbo_img())?;
    let cp = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs_mod)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L4 compute pipeline: {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_fill_buffer(cb, src_b, 0, 64, 0x1122_3344);
        let mb = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)];
        ctx.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &mb,
            &[],
            &[],
        );
        ctx.device.cmd_copy_buffer(
            cb,
            src_b,
            ubo_b,
            &[vk::BufferCopy {
                src_offset: 0,
                dst_offset: 0,
                size: 64,
            }],
        );
        let mb2 = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)];
        ctx.device.cmd_pipeline_barrier(
            cb,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::COMPUTE_SHADER,
            vk::DependencyFlags::empty(),
            &mb2,
            &[],
            &[],
        );
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cp);
        let bi0 = [vk::DescriptorBufferInfo::default()
            .buffer(ubo_b)
            .offset(0)
            .range(64)];
        let bi1 = [vk::DescriptorBufferInfo::default()
            .buffer(ssbo_b)
            .offset(0)
            .range(256)];
        let ii2 = [vk::DescriptorImageInfo::default()
            .image_view(iview)
            .image_layout(vk::ImageLayout::GENERAL)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .buffer_info(&bi0),
            vk::WriteDescriptorSet::default()
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&bi1),
            vk::WriteDescriptorSet::default()
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&ii2),
        ];
        ctx.push_desc_ext.cmd_push_descriptor_set(
            cb,
            vk::PipelineBindPoint::COMPUTE,
            pl,
            0,
            &writes,
        );
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;

    let ssbo_bytes = ctx.read_buffer(ssbo_m, 32)?;
    for lane in 0..8u32 {
        let got = u32::from_le_bytes(
            ssbo_bytes[(lane as usize) * 4..(lane as usize) * 4 + 4]
                .try_into()
                .unwrap(),
        );
        let expected = (0x1122_3344 ^ 1) + lane;
        if got != expected {
            return Err(format!("L4 lane {lane}: got {got:#x} != expected {expected:#x}"));
        }
    }
    let img_bytes = ctx.copy_img_to_buf(img, 8, 1, vk::ImageAspectFlags::COLOR, 32)?;
    if &img_bytes[0..4] != &[0, 255, 0, 255] {
        return Err(format!("L4 storage image pixel 0 {:?}", &img_bytes[0..4]));
    }

    unsafe {
        ctx.device.destroy_pipeline(cp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs_mod, None);
        ctx.device.destroy_image_view(iview, None);
        ctx.device.destroy_image(img, None);
        ctx.device.free_memory(imem, None);
        for (b, m) in [(src_b, src_m), (ubo_b, ubo_m), (ssbo_b, ssbo_m)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

fn run_l5(ctx: &VkCtx) -> Result<(), String> {
    let tris = [[[-0.5f32, -0.5, 0.0], [1.5, -0.5, 0.0], [-0.5, 1.5, 0.0]]];
    let (blas, bvb, bvmem) =
        build_triangle_blas(ctx, &tris, vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)?;
    let id_xf = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let (tlas, tib, timem) = build_or_update_tlas(
        ctx,
        &[(id_xf, blas.va, 0)],
        vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE,
        None,
    )?;

    let (rays_b, rays_m) = ctx.alloc_buffer(32, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let mut rdata = Vec::new();
    for f in [0.1f32, 0.1, 1.0, 0.0, 0.9, 0.9, 1.0, 0.0] {
        rdata.extend_from_slice(&f.to_le_bytes());
    }
    ctx.upload_buffer(rays_m, &rdata)?;
    let (out_b, out_m) = ctx.alloc_buffer(16, vk::BufferUsageFlags::STORAGE_BUFFER)?;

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
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L5 dsl: {e:?}"))?;
    let dsls = [dsl];
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls),
            None,
        )
    }
    .map_err(|e| format!("L5 pl: {e:?}"))?;
    let cs_mod = ctx.create_shader(&spv_l5_ray_query_comp())?;
    let cp = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs_mod)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L5 compute pipe: {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cp);
        let as_handles = [tlas.as_handle];
        let mut w_as =
            vk::WriteDescriptorSetAccelerationStructureKHR::default().acceleration_structures(&as_handles);
        let bi1 = [vk::DescriptorBufferInfo::default()
            .buffer(rays_b)
            .offset(0)
            .range(32)];
        let bi2 = [vk::DescriptorBufferInfo::default()
            .buffer(out_b)
            .offset(0)
            .range(16)];
        let mut w0 = vk::WriteDescriptorSet::default()
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .push_next(&mut w_as);
        w0.descriptor_count = 1;
        let writes = [
            w0,
            vk::WriteDescriptorSet::default()
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&bi1),
            vk::WriteDescriptorSet::default()
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&bi2),
        ];
        ctx.push_desc_ext.cmd_push_descriptor_set(
            cb,
            vk::PipelineBindPoint::COMPUTE,
            pl,
            0,
            &writes,
        );
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;

    let out_bytes = ctx.read_buffer(out_m, 8)?;
    let r0 = u32::from_le_bytes(out_bytes[0..4].try_into().unwrap());
    let r1 = u32::from_le_bytes(out_bytes[4..8].try_into().unwrap());
    if (r0, r1) != (1, 0) {
        return Err(format!("L5 RayQuery expected (1, 0), got ({r0}, {r1})"));
    }

    unsafe {
        ctx.device.destroy_pipeline(cp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs_mod, None);
        for (b, m) in [(rays_b, rays_m), (out_b, out_m), (bvb, bvmem), (tib, timem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        ctx.accel_ext.destroy_acceleration_structure(tlas.as_handle, None);
        ctx.device.destroy_buffer(tlas.buf, None);
        ctx.device.free_memory(tlas.mem, None);
        ctx.accel_ext.destroy_acceleration_structure(blas.as_handle, None);
        ctx.device.destroy_buffer(blas.buf, None);
        ctx.device.free_memory(blas.mem, None);
    }
    Ok(())
}

fn run_l6(ctx: &VkCtx) -> Result<(), String> {
    // Primary receiver at z=0.0 covering [0..2, 0..2]; vertical shadow wall at x=0.7, y in [0..0.6], z in [0.05..1.0]
    let tris = [
        [[0.0f32, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
        [[0.7, 0.0, 0.05], [0.7, 0.6, 0.05], [0.7, 0.0, 1.0]],
    ];
    let (blas, bvb, bvmem) =
        build_triangle_blas(ctx, &tris, vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE)?;
    let id_xf = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let (tlas, tib, timem) = build_or_update_tlas(
        ctx,
        &[(id_xf, blas.va, 0)],
        vk::BuildAccelerationStructureFlagsKHR::PREFER_FAST_TRACE,
        None,
    )?;

    const W: u32 = 64;
    const H: u32 = 64;
    let (out_img, out_mem, out_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(
                vk::ShaderStageFlags::RAYGEN_KHR | vk::ShaderStageFlags::CLOSEST_HIT_KHR,
            ),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L6 dsl: {e:?}"))?;
    let dsls = [dsl];
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls),
            None,
        )
    }
    .map_err(|e| format!("L6 pl: {e:?}"))?;

    let m_rg = ctx.create_shader(&spv_rt_raygen(2.0))?;
    let m_ms0 = ctx.create_shader(&spv_rt_miss_const([0.0, 0.0, 0.8, 1.0]))?;
    let m_ms1 = ctx.create_shader(&spv_rt_shadow_miss())?;
    let m_ch = ctx.create_shader(&spv_rt_chit_multibounce_shadow())?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(m_rg)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(m_ms0)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(m_ms1)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(m_ch)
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
    let rt_pipe = unsafe {
        ctx.rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[vk::RayTracingPipelineCreateInfoKHR::default()
                .stages(&stages)
                .groups(&groups)
                .max_pipeline_ray_recursion_depth(2)
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L6 create_ray_tracing_pipelines: {e:?}"))?[0];

    let handles = unsafe {
        ctx.rt_ext
            .get_ray_tracing_shader_group_handles(rt_pipe, 0, 4, 4 * 32)
    }
    .map_err(|e| format!("L6 get_rt_handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; 256];
    sbt_bytes[0..32].copy_from_slice(&handles[0..32]); // RG @ +0
    sbt_bytes[64..96].copy_from_slice(&handles[32..64]); // Miss0 @ +64
    sbt_bytes[96..128].copy_from_slice(&handles[64..96]); // Miss1 @ +96
    sbt_bytes[128..160].copy_from_slice(&handles[96..128]); // Hit0 @ +128
    let (sbt_b, sbt_m) = ctx.alloc_buffer(
        sbt_bytes.len() as u64,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.upload_buffer(sbt_m, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_b);

    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, rt_pipe);
        let as_handles = [tlas.as_handle];
        let mut w_as =
            vk::WriteDescriptorSetAccelerationStructureKHR::default().acceleration_structures(&as_handles);
        let ii1 = [vk::DescriptorImageInfo::default()
            .image_view(out_view)
            .image_layout(vk::ImageLayout::GENERAL)];
        let mut w0 = vk::WriteDescriptorSet::default()
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .push_next(&mut w_as);
        w0.descriptor_count = 1;
        let writes = [
            w0,
            vk::WriteDescriptorSet::default()
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                .image_info(&ii1),
        ];
        ctx.push_desc_ext.cmd_push_descriptor_set(
            cb,
            vk::PipelineBindPoint::RAY_TRACING_KHR,
            pl,
            0,
            &writes,
        );
        let rg = vk::StridedDeviceAddressRegionKHR {
            device_address: sbt_va,
            stride: 32,
            size: 32,
        };
        let ms = vk::StridedDeviceAddressRegionKHR {
            device_address: sbt_va + 64,
            stride: 32,
            size: 64,
        };
        let ht = vk::StridedDeviceAddressRegionKHR {
            device_address: sbt_va + 128,
            stride: 32,
            size: 32,
        };
        let call = vk::StridedDeviceAddressRegionKHR::default();
        ctx.rt_ext.cmd_trace_rays(cb, &rg, &ms, &ht, &call, W, H, 1);
    })?;

    let raw = ctx.copy_img_to_buf(
        out_img,
        W,
        H,
        vk::ImageAspectFlags::COLOR,
        u64::from(W * H * 4),
    )?;
    // (6, 6) -> world (0.1875, 0.1875): shadowed -> dark red [51, 0, 0, 255]
    // (6, 32) -> world (0.1875, 1.0): lit -> green [0, 255, 0, 255]
    // (48, 48) -> world (1.5, 1.5): miss -> blue [0, 0, 204, 255]
    let p_shad = ((6 * W + 6) * 4) as usize;
    let p_lit = ((32 * W + 6) * 4) as usize;
    let p_miss = ((48 * W + 48) * 4) as usize;
    let s_px = &raw[p_shad..p_shad + 4];
    let l_px = &raw[p_lit..p_lit + 4];
    let m_px = &raw[p_miss..p_miss + 4];
    if s_px[0] < 35 || s_px[1] > 10 || l_px != [0, 255, 0, 255] || m_px[2] < 180 {
        return Err(format!(
            "L6 multi-bounce RT failed: shad={s_px:?} lit={l_px:?} miss={m_px:?}"
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(rt_pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        for m in [m_rg, m_ms0, m_ms1, m_ch] {
            ctx.device.destroy_shader_module(m, None);
        }
        ctx.device.destroy_image_view(out_view, None);
        ctx.device.destroy_image(out_img, None);
        ctx.device.free_memory(out_mem, None);
        for (b, m) in [(sbt_b, sbt_m), (bvb, bvmem), (tib, timem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        ctx.accel_ext.destroy_acceleration_structure(tlas.as_handle, None);
        ctx.device.destroy_buffer(tlas.buf, None);
        ctx.device.free_memory(tlas.mem, None);
        ctx.accel_ext.destroy_acceleration_structure(blas.as_handle, None);
        ctx.device.destroy_buffer(blas.buf, None);
        ctx.device.free_memory(blas.mem, None);
    }
    Ok(())
}

fn run_l7(ctx: &VkCtx) -> Result<(), String> {
    // TLAS in-place UPDATE refit test: move instance X from [0..0.5] to [1.0..1.5]
    let tris = [[[0.0f32, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 0.5, 0.0]]];
    let (blas, bvb, bvmem) = build_triangle_blas(
        ctx,
        &tris,
        vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE,
    )?;
    let xf0 = [[1.0f32, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let (tlas, tib, timem) = build_or_update_tlas(
        ctx,
        &[(xf0, blas.va, 0)],
        vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE,
        None,
    )?;

    const W: u32 = 64;
    const H: u32 = 64;
    let (out_img, out_mem, out_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR),
    ];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L7 dsl: {e:?}"))?;
    let dsls = [dsl];
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls),
            None,
        )
    }
    .map_err(|e| format!("L7 pl: {e:?}"))?;

    let m_rg = ctx.create_shader(&spv_rt_raygen(2.0))?;
    let m_ms = ctx.create_shader(&spv_rt_miss_const([0.0, 0.0, 1.0, 1.0]))?;
    let m_ch = ctx.create_shader(&spv_rt_chit_const([1.0, 0.0, 0.0, 1.0]))?;
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(m_rg)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(m_ms)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(m_ch)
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
    let rt_pipe = unsafe {
        ctx.rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[vk::RayTracingPipelineCreateInfoKHR::default()
                .stages(&stages)
                .groups(&groups)
                .max_pipeline_ray_recursion_depth(1)
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L7 rt pipe: {e:?}"))?[0];

    let handles = unsafe {
        ctx.rt_ext
            .get_ray_tracing_shader_group_handles(rt_pipe, 0, 3, 3 * 32)
    }
    .map_err(|e| format!("L7 handles: {e:?}"))?;
    let mut sbt_bytes = vec![0u8; 192];
    sbt_bytes[0..32].copy_from_slice(&handles[0..32]);
    sbt_bytes[64..96].copy_from_slice(&handles[32..64]);
    sbt_bytes[128..160].copy_from_slice(&handles[64..96]);
    let (sbt_b, sbt_m) = ctx.alloc_buffer(
        192,
        vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS,
    )?;
    ctx.upload_buffer(sbt_m, &sbt_bytes)?;
    let sbt_va = ctx.buffer_va(sbt_b);

    let trace = || -> Result<Vec<u8>, String> {
        ctx.record_and_submit(|cb| unsafe {
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, rt_pipe);
            let as_handles = [tlas.as_handle];
            let mut w_as = vk::WriteDescriptorSetAccelerationStructureKHR::default()
                .acceleration_structures(&as_handles);
            let ii1 = [vk::DescriptorImageInfo::default()
                .image_view(out_view)
                .image_layout(vk::ImageLayout::GENERAL)];
            let mut w0 = vk::WriteDescriptorSet::default()
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
                .push_next(&mut w_as);
            w0.descriptor_count = 1;
            let writes = [
                w0,
                vk::WriteDescriptorSet::default()
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&ii1),
            ];
            ctx.push_desc_ext.cmd_push_descriptor_set(
                cb,
                vk::PipelineBindPoint::RAY_TRACING_KHR,
                pl,
                0,
                &writes,
            );
            let rg = vk::StridedDeviceAddressRegionKHR {
                device_address: sbt_va,
                stride: 32,
                size: 32,
            };
            let ms = vk::StridedDeviceAddressRegionKHR {
                device_address: sbt_va + 64,
                stride: 32,
                size: 32,
            };
            let ht = vk::StridedDeviceAddressRegionKHR {
                device_address: sbt_va + 128,
                stride: 32,
                size: 32,
            };
            let call = vk::StridedDeviceAddressRegionKHR::default();
            ctx.rt_ext.cmd_trace_rays(cb, &rg, &ms, &ht, &call, W, H, 1);
        })?;
        ctx.copy_img_to_buf(
            out_img,
            W,
            H,
            vk::ImageAspectFlags::COLOR,
            u64::from(W * H * 4),
        )
    };

    // Pixel (4, 4) -> (0.125, 0.125) hits; pixel (36, 4) -> (1.125, 0.125) misses.
    let p_a = ((4 * W + 4) * 4) as usize;
    let p_b = ((4 * W + 36) * 4) as usize;
    let b0 = trace()?;
    if b0[p_a..p_a + 4] != [255, 0, 0, 255] || b0[p_b..p_b + 4] != [0, 0, 255, 255] {
        return Err(format!(
            "L7 pre-refit mismatch: A={:?} B={:?}",
            &b0[p_a..p_a + 4],
            &b0[p_b..p_b + 4]
        ));
    }

    // Refit TLAS in-place translating instance by +1.0 on X
    let xf1 = [[1.0f32, 0.0, 0.0, 1.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    let _ = build_or_update_tlas(
        ctx,
        &[(xf1, blas.va, 0)],
        vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE,
        Some((&tlas, tib, timem)),
    )?;
    let b1 = trace()?;
    if b1[p_a..p_a + 4] != [0, 0, 255, 255] || b1[p_b..p_b + 4] != [255, 0, 0, 255] {
        return Err(format!(
            "L7 post-refit mismatch: A={:?} B={:?}",
            &b1[p_a..p_a + 4],
            &b1[p_b..p_b + 4]
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(rt_pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        for m in [m_rg, m_ms, m_ch] {
            ctx.device.destroy_shader_module(m, None);
        }
        ctx.device.destroy_image_view(out_view, None);
        ctx.device.destroy_image(out_img, None);
        ctx.device.free_memory(out_mem, None);
        for (b, m) in [(sbt_b, sbt_m), (bvb, bvmem), (tib, timem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        ctx.accel_ext.destroy_acceleration_structure(tlas.as_handle, None);
        ctx.device.destroy_buffer(tlas.buf, None);
        ctx.device.free_memory(tlas.mem, None);
        ctx.accel_ext.destroy_acceleration_structure(blas.as_handle, None);
        ctx.device.destroy_buffer(blas.buf, None);
        ctx.device.free_memory(blas.mem, None);
    }
    Ok(())
}

fn run_l8(ctx: &VkCtx) -> Result<(), String> {
    const W: u32 = 32;
    const H: u32 = 32;
    let (mrt0, m0_mem, v0) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (mrt1, m1_mem, v1) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (ds_img, ds_mem, ds_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::D32_SFLOAT_S8_UINT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
    )?;
    let (blit_dst, bd_mem, bd_view) = ctx.alloc_image_2d(
        64,
        64,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let mut q_vb = Vec::new();
    let push_quad = |buf: &mut Vec<u8>, x0: f32, x1: f32, col: [f32; 4]| {
        for (x, y) in [(x0, -1.0f32), (x1, -1.0), (x1, 1.0), (x0, -1.0), (x1, 1.0), (x0, 1.0)] {
            for f in [x, y, 0.5, col[0], col[1], col[2], col[3]] {
                buf.extend_from_slice(&f.to_le_bytes());
            }
        }
    };
    push_quad(&mut q_vb, -1.0, 0.0, [0.0, 0.0, 0.0, 1.0]); // left half stencil writer
    push_quad(&mut q_vb, -1.0, 1.0, [0.0, 1.0, 0.0, 1.0]); // fullscreen green for MRT0 (+ yellow MRT1)
    let (vb, vmem) = ctx.alloc_buffer(q_vb.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(vmem, &q_vb)?;

    let vs_mod = ctx.create_shader(&spv_pos_col_vs())?;
    let fs_mod = ctx.create_shader(&spv_mrt_fs())?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L8 pl: {e:?}"))?;

    let vbind = [vk::VertexInputBindingDescription::default()
        .binding(0)
        .stride(28)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let vattr = [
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
        .vertex_binding_descriptions(&vbind)
        .vertex_attribute_descriptions(&vattr);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ba = [
        vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA),
        vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA),
    ];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs_mod)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs_mod)
            .name(c"main"),
    ];
    let fmts = [vk::Format::R8G8B8A8_UNORM, vk::Format::R8G8B8A8_UNORM];
    let mut rend_mrt = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&fmts)
        .depth_attachment_format(vk::Format::D32_SFLOAT_S8_UINT)
        .stencil_attachment_format(vk::Format::D32_SFLOAT_S8_UINT);

    let st_write_face = vk::StencilOpState::default()
        .fail_op(vk::StencilOp::REPLACE)
        .pass_op(vk::StencilOp::REPLACE)
        .depth_fail_op(vk::StencilOp::REPLACE)
        .compare_op(vk::CompareOp::ALWAYS)
        .compare_mask(0xff)
        .write_mask(0xff)
        .reference(1);
    let ds_write = vk::PipelineDepthStencilStateCreateInfo::default()
        .stencil_test_enable(true)
        .front(st_write_face)
        .back(st_write_face);
    let st_test_face = vk::StencilOpState::default()
        .fail_op(vk::StencilOp::KEEP)
        .pass_op(vk::StencilOp::KEEP)
        .depth_fail_op(vk::StencilOp::KEEP)
        .compare_op(vk::CompareOp::EQUAL)
        .compare_mask(0xff)
        .write_mask(0x00)
        .reference(1);
    let ds_test = vk::PipelineDepthStencilStateCreateInfo::default()
        .stencil_test_enable(true)
        .front(st_test_face)
        .back(st_test_face);

    let p_write = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .push_next(&mut rend_mrt)
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp_st)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds_write)
                .color_blend_state(&cb_st)
                .dynamic_state(&dyn_st)
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L8 write pipe: {e:?}"))?[0];
    let p_test = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .push_next(&mut rend_mrt)
                .stages(&stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp_st)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds_test)
                .color_blend_state(&cb_st)
                .dynamic_state(&dyn_st)
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L8 test pipe: {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        let col_atts = [v0, v1].map(|v| {
            vk::RenderingAttachmentInfo::default()
                .image_view(v)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)
                .clear_value(vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.0, 0.0, 0.0, 1.0],
                    },
                })
        });
        let ds_att = vk::RenderingAttachmentInfo::default()
            .image_view(ds_view)
            .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            });
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: W,
                    height: H,
                },
            })
            .layer_count(1)
            .color_attachments(&col_atts)
            .depth_attachment(&ds_att)
            .stencil_attachment(&ds_att);
        ctx.device.cmd_begin_rendering(cb, &ri);
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: W as f32,
                height: H as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: vk::Extent2D {
                    width: W,
                    height: H,
                },
            }],
        );
        ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, p_write);
        ctx.device.cmd_draw(cb, 6, 1, 0, 0);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, p_test);
        ctx.device.cmd_draw(cb, 6, 1, 6, 0);
        // Clear top-left 8x8 rect of attachment 0 to magenta
        let ca = [vk::ClearAttachment {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            color_attachment: 0,
            clear_value: vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [1.0, 0.0, 1.0, 1.0],
                },
            },
        }];
        let cr = [vk::ClearRect {
            rect: vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: 8,
                    height: 8,
                },
            },
            base_array_layer: 0,
            layer_count: 1,
        }];
        ctx.device.cmd_clear_attachments(cb, &ca, &cr);
        ctx.device.cmd_end_rendering(cb);

        // Blit MRT1 (32x32) -> blit_dst (64x64)
        let blit = [vk::ImageBlit::default()
            .src_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .src_offsets([
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D {
                    x: W as i32,
                    y: H as i32,
                    z: 1,
                },
            ])
            .dst_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .dst_offsets([
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D {
                    x: 64,
                    y: 64,
                    z: 1,
                },
            ])];
        ctx.device.cmd_blit_image(
            cb,
            mrt1,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            blit_dst,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &blit,
            vk::Filter::NEAREST,
        );
    })?;

    let raw0 = ctx.copy_img_to_buf(mrt0, W, H, vk::ImageAspectFlags::COLOR, u64::from(W * H * 4))?;
    let raw_b = ctx.copy_img_to_buf(blit_dst, 64, 64, vk::ImageAspectFlags::COLOR, 64 * 64 * 4)?;
    let p_clear = ((4 * W + 4) * 4) as usize;
    let p_pass = ((20 * W + 8) * 4) as usize;
    let p_fail = ((20 * W + 24) * 4) as usize;
    let b_pass = ((40 * 64 + 16) * 4) as usize;
    let b_fail = ((40 * 64 + 48) * 4) as usize;
    if raw0[p_clear..p_clear + 4] != [255, 0, 255, 255]
        || raw0[p_pass..p_pass + 4] != [0, 255, 0, 255]
        || raw0[p_fail..p_fail + 4] != [0, 0, 0, 255]
        || raw_b[b_pass..b_pass + 4] != [255, 255, 0, 255]
        || raw_b[b_fail..b_fail + 4] != [0, 0, 0, 255]
    {
        return Err(format!(
            "L8 MRT/stencil/clear/blit mismatch: clear={:?} pass={:?} fail={:?} blit_pass={:?} blit_fail={:?}",
            &raw0[p_clear..p_clear + 4],
            &raw0[p_pass..p_pass + 4],
            &raw0[p_fail..p_fail + 4],
            &raw_b[b_pass..b_pass + 4],
            &raw_b[b_fail..b_fail + 4],
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(p_write, None);
        ctx.device.destroy_pipeline(p_test, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_buffer(vb, None);
        ctx.device.free_memory(vmem, None);
        for (i, m, v) in [
            (mrt0, m0_mem, v0),
            (mrt1, m1_mem, v1),
            (ds_img, ds_mem, ds_view),
            (blit_dst, bd_mem, bd_view),
        ] {
            ctx.device.destroy_image_view(v, None);
            ctx.device.destroy_image(i, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

fn main() {
    let filter = parse_only_filter();
    let ctx = match VkCtx::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("FAIL: VkCtx init: {e}");
            std::process::exit(1);
        }
    };
    let suites: [(&str, fn(&VkCtx) -> Result<(), String>); 8] = [
        ("L1", run_l1),
        ("L2", run_l2),
        ("L3", run_l3),
        ("L4", run_l4),
        ("L5", run_l5),
        ("L6", run_l6),
        ("L7", run_l7),
        ("L8", run_l8),
    ];
    let mut ran = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for (name, f) in suites {
        if let Some(ref only) = filter {
            if !only.contains(name) {
                continue;
            }
        }
        ran += 1;
        match f(&ctx) {
            Ok(()) => println!("PASS {name}"),
            Err(e) => {
                eprintln!("FAIL {name}: {e}");
                failed.push(name.to_string());
            }
        }
    }
    drop(ctx);
    if ran == 0 {
        eprintln!("FAIL: --only filter matched no tests");
        std::process::exit(1);
    }
    if !failed.is_empty() {
        eprintln!("FAILED {}/{} WORKLOADS: {failed:?}", failed.len(), ran);
        std::process::exit(1);
    }
    println!("ALL {ran} WORKLOADS PASSED");
}
