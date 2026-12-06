//! End-to-end RDNA4 Vulkan 1.3 + Hardware Ray Tracing gate driving `libatrium_vk_icd.so`
//! directly through its C ABI (`vk_icdGetInstanceProcAddr` loaded via `libloading`,
//! wrapped in `ash::Entry::from_static_fn`, with zero dependency on system `libvulkan.so.1`).
//!
//! Environment:
//! - `ATRIUM_VK_ICD_LIB`: path to `libatrium_vk_icd.so` (or `.dylib` on macOS)
//! - `ATRIUM_VK_ICD_SOCKET`: daemon UNIX socket path (default `/tmp/atrium-gpu.sock`)
//!
//! CLI:
//! - `--only L1` or `--only L1,L3,L6` to run a subset of workloads `L1..L20`

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::path::PathBuf;

use ash::khr::{acceleration_structure, push_descriptor, ray_tracing_pipeline, surface as khr_surface, swapchain as khr_swapchain};
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Instruction, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
    FunctionControl, ImageFormat, ImageOperands, LoopControl, MemoryModel, MemorySemantics, Op,
    Scope, StorageClass,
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
    has_swapchain: bool,
    has_bc_formats: bool,
    has_multiview_subpass: bool,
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

        let avail_inst_exts = unsafe { entry.enumerate_instance_extension_properties(None) }
            .unwrap_or_default();
        let has_inst_ext = |target: &CStr| {
            avail_inst_exts.iter().any(|e| {
                // SAFETY: `extension_name` is a NUL-terminated fixed-size C char array.
                let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                name == target
            })
        };
        let mut inst_exts: Vec<*const std::ffi::c_char> = Vec::new();
        if has_inst_ext(c"VK_KHR_surface") && has_inst_ext(c"VK_EXT_atrium_surface") {
            inst_exts.push(c"VK_KHR_surface".as_ptr());
            inst_exts.push(c"VK_EXT_atrium_surface".as_ptr());
        }

        let app_name = CString::new("loader_rdna4_vulkan13_rt_gate").unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .api_version(vk::API_VERSION_1_3);
        let create_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&inst_exts);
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

        let avail_dev_exts = unsafe { instance.enumerate_device_extension_properties(phys) }
            .unwrap_or_default();
        let has_dev_ext = |target: &CStr| {
            avail_dev_exts.iter().any(|e| {
                // SAFETY: `extension_name` is a NUL-terminated fixed-size C char array.
                let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                name == target
            })
        };
        let has_swapchain = has_dev_ext(c"VK_KHR_swapchain");
        let has_multiview_ext = has_dev_ext(c"VK_KHR_multiview");
        let has_rp2_ext = has_dev_ext(c"VK_KHR_create_renderpass2");

        let mut avail_v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut avail_f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut avail_v11);
        unsafe { instance.get_physical_device_features2(phys, &mut avail_f2) };
        let has_bc_formats = avail_f2.features.texture_compression_bc == vk::TRUE;
        let has_multiview_subpass =
            has_multiview_ext && has_rp2_ext && avail_v11.multiview == vk::TRUE;

        let mut exts: Vec<*const std::ffi::c_char> = vec![
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_synchronization2".as_ptr(),
            c"VK_KHR_push_descriptor".as_ptr(),
            c"VK_KHR_buffer_device_address".as_ptr(),
            c"VK_KHR_deferred_host_operations".as_ptr(),
            c"VK_KHR_acceleration_structure".as_ptr(),
            c"VK_KHR_ray_query".as_ptr(),
            c"VK_KHR_ray_tracing_pipeline".as_ptr(),
            c"VK_EXT_descriptor_indexing".as_ptr(),
            c"VK_KHR_timeline_semaphore".as_ptr(),
            c"VK_KHR_shader_integer_dot_product".as_ptr(),
            c"VK_KHR_8bit_storage".as_ptr(),
            c"VK_KHR_16bit_storage".as_ptr(),
            c"VK_KHR_shader_terminate_invocation".as_ptr(),
            c"VK_KHR_zero_initialize_workgroup_memory".as_ptr(),
            c"VK_KHR_sampler_mirror_clamp_to_edge".as_ptr(),
        ];
        if has_swapchain {
            exts.push(c"VK_KHR_swapchain".as_ptr());
        }
        if has_multiview_ext {
            exts.push(c"VK_KHR_multiview".as_ptr());
        }
        if has_rp2_ext {
            exts.push(c"VK_KHR_create_renderpass2".as_ptr());
        }

        let core_feats = vk::PhysicalDeviceFeatures::default()
            .sampler_anisotropy(true)
            .fill_mode_non_solid(true)
            .full_draw_index_uint32(true)
            .independent_blend(true)
            .logic_op(true)
            .multi_draw_indirect(true)
            .draw_indirect_first_instance(true)
            .depth_clamp(true)
            .depth_bias_clamp(true)
            .depth_bounds(true)
            .shader_image_gather_extended(true)
            .image_cube_array(true)
            .vertex_pipeline_stores_and_atomics(true)
            .fragment_stores_and_atomics(true)
            .shader_storage_image_extended_formats(true)
            .shader_storage_image_read_without_format(true)
            .shader_storage_image_write_without_format(true)
            .shader_int64(true)
            .shader_int16(true)
            .texture_compression_bc(has_bc_formats);
        let mut v11_feats = vk::PhysicalDeviceVulkan11Features::default()
            .shader_draw_parameters(true)
            .storage_buffer16_bit_access(true)
            .uniform_and_storage_buffer16_bit_access(true)
            .multiview(has_multiview_subpass);
        let mut v12_feats = vk::PhysicalDeviceVulkan12Features::default()
            .draw_indirect_count(true)
            .host_query_reset(true)
            .timeline_semaphore(true)
            .shader_buffer_int64_atomics(true)
            .shader_float16(true)
            .storage_buffer8_bit_access(true)
            .uniform_and_storage_buffer8_bit_access(true)
            .shader_int8(true)
            .sampler_mirror_clamp_to_edge(true)
            .descriptor_indexing(true)
            .shader_uniform_buffer_array_non_uniform_indexing(true)
            .shader_sampled_image_array_non_uniform_indexing(true)
            .shader_storage_buffer_array_non_uniform_indexing(true)
            .shader_storage_image_array_non_uniform_indexing(true)
            .descriptor_binding_partially_bound(true)
            .descriptor_binding_variable_descriptor_count(true)
            .runtime_descriptor_array(true)
            .scalar_block_layout(true)
            .uniform_buffer_standard_layout(true);
        let mut v13_feats = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true)
            .shader_demote_to_helper_invocation(true)
            .shader_terminate_invocation(true)
            .shader_integer_dot_product(true)
            .shader_zero_initialize_workgroup_memory(true);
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
            .push_next(&mut v11_feats)
            .push_next(&mut v12_feats)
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
            has_swapchain,
            has_bc_formats,
            has_multiview_subpass,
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
    fn alloc_image_2d_sampled(
        &self,
        width: u32,
        height: u32,
        mip_levels: u32,
        array_layers: u32,
        samples: vk::SampleCountFlags,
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
            .samples(samples)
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
        self.alloc_image_2d_sampled(
            width,
            height,
            mip_levels,
            array_layers,
            vk::SampleCountFlags::TYPE_1,
            format,
            usage,
            flags,
            view_type,
            aspect,
        )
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

// ── Workloads L9..L12 (Phase 6B) ───────────────────────────────────────────────

/// Compute shader for L9:
/// binding 0: runtime_array of SSBOs `{ u32 data[]; }` (NonUniform indexed)
/// binding 1: runtime_array of texture2D (NonUniform indexed)
/// binding 2: scalar sampler
/// binding 3: output SSBO `{ uvec4 out[]; }` (indexed by lane = GlobalInvocationID.x)
fn spv_l9_descriptor_indexing_comp() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::ShaderNonUniform);
    b.capability(Capability::RuntimeDescriptorArray);
    b.capability(Capability::StorageBufferArrayNonUniformIndexing);
    b.capability(Capability::SampledImageArrayNonUniformIndexing);
    b.extension("SPV_EXT_descriptor_indexing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let v4u = b.type_vector(u32_t, 4);

    // binding 0: runtime array of SSBO structs { u32 vals[]; }
    let rta_u32 = b.type_runtime_array(u32_t);
    b.decorate(rta_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let in_st = b.type_struct([rta_u32]);
    b.decorate(in_st, Decoration::Block, []);
    b.member_decorate(in_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let in_arr_st = b.type_runtime_array(in_st);
    let p_in_arr = b.type_pointer(None, StorageClass::StorageBuffer, in_arr_st);
    let p_in_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_in_bufs = b.variable(p_in_arr, None, StorageClass::StorageBuffer, None);
    b.decorate(v_in_bufs, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_in_bufs, Decoration::Binding, [Operand::LiteralBit32(0)]);

    // binding 1: runtime array of sampled texture2D
    let img2d = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let img_arr = b.type_runtime_array(img2d);
    let p_img_arr = b.type_pointer(None, StorageClass::UniformConstant, img_arr);
    let p_img_elem = b.type_pointer(None, StorageClass::UniformConstant, img2d);
    let v_imgs = b.variable(p_img_arr, None, StorageClass::UniformConstant, None);
    b.decorate(v_imgs, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_imgs, Decoration::Binding, [Operand::LiteralBit32(1)]);

    // binding 2: scalar sampler
    let samp_t = b.type_sampler();
    let simg_t = b.type_sampled_image(img2d);
    let p_samp = b.type_pointer(None, StorageClass::UniformConstant, samp_t);
    let v_samp = b.variable(p_samp, None, StorageClass::UniformConstant, None);
    b.decorate(v_samp, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_samp, Decoration::Binding, [Operand::LiteralBit32(2)]);

    // binding 3: output SSBO { uvec4 results[]; }
    let rta_v4u = b.type_runtime_array(v4u);
    b.decorate(rta_v4u, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let out_st = b.type_struct([rta_v4u]);
    b.decorate(out_st, Decoration::Block, []);
    b.member_decorate(out_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_out_st = b.type_pointer(None, StorageClass::StorageBuffer, out_st);
    let p_out_v4u = b.type_pointer(None, StorageClass::StorageBuffer, v4u);
    let v_out = b.variable(p_out_st, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, [Operand::LiteralBit32(3)]);

    // binding 4: index lookup table SSBO { uvec2 pairs[]; } -> (buf_idx, img_idx) per lane
    let v2u = b.type_vector(u32_t, 2);
    let rta_v2u = b.type_runtime_array(v2u);
    b.decorate(rta_v2u, Decoration::ArrayStride, [Operand::LiteralBit32(8)]);
    let idx_st = b.type_struct([rta_v2u]);
    b.decorate(idx_st, Decoration::Block, []);
    b.member_decorate(idx_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_idx_st = b.type_pointer(None, StorageClass::StorageBuffer, idx_st);
    let p_idx_v2u = b.type_pointer(None, StorageClass::StorageBuffer, v2u);
    let v_idxs = b.variable(p_idx_st, None, StorageClass::StorageBuffer, None);
    b.decorate(v_idxs, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_idxs, Decoration::Binding, [Operand::LiteralBit32(4)]);

    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf255 = b.constant_bit32(f32_t, 255.0f32.to_bits());
    let uv = b.constant_composite(v2f, [cf05, cf05]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let lane = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let idx_ptr = b.access_chain(p_idx_v2u, None, v_idxs, [c0, lane]).unwrap();
    let pair = b.load(v2u, None, idx_ptr, None, []).unwrap();
    let buf_idx = b.composite_extract(u32_t, None, pair, [0]).unwrap();
    let img_idx = b.composite_extract(u32_t, None, pair, [1]).unwrap();
    b.decorate(buf_idx, Decoration::NonUniform, []);
    b.decorate(img_idx, Decoration::NonUniform, []);

    let buf_ptr = b
        .access_chain(p_in_u32, None, v_in_bufs, [buf_idx, c0, c0])
        .unwrap();
    b.decorate(buf_ptr, Decoration::NonUniform, []);
    let buf_word = b.load(u32_t, None, buf_ptr, None, []).unwrap();

    let img_ptr = b.access_chain(p_img_elem, None, v_imgs, [img_idx]).unwrap();
    b.decorate(img_ptr, Decoration::NonUniform, []);
    let img_val = b.load(img2d, None, img_ptr, None, []).unwrap();
    let samp_val = b.load(samp_t, None, v_samp, None, []).unwrap();
    let simg = b.sampled_image(simg_t, None, img_val, samp_val).unwrap();
    let tex = b
        .image_sample_explicit_lod(v4f, None, simg, uv, ImageOperands::LOD, [Operand::IdRef(cf0)])
        .unwrap();
    let tr = b.composite_extract(f32_t, None, tex, [0]).unwrap();
    let tg = b.composite_extract(f32_t, None, tex, [1]).unwrap();
    let tb = b.composite_extract(f32_t, None, tex, [2]).unwrap();
    let sr = b.f_mul(f32_t, None, tr, cf255).unwrap();
    let sg = b.f_mul(f32_t, None, tg, cf255).unwrap();
    let sb = b.f_mul(f32_t, None, tb, cf255).unwrap();
    let ur = b.convert_f_to_u(u32_t, None, sr).unwrap();
    let ug = b.convert_f_to_u(u32_t, None, sg).unwrap();
    let ub = b.convert_f_to_u(u32_t, None, sb).unwrap();

    let res = b.composite_construct(v4u, None, [buf_word, ur, ug, ub]).unwrap();
    let out_ptr = b.access_chain(p_out_v4u, None, v_out, [c0, lane]).unwrap();
    b.store(out_ptr, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        m,
        "main",
        [v_in_bufs, v_imgs, v_samp, v_out, v_idxs, v_gid],
    );
    b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [4, 1, 1]);
    assemble(b)
}

/// Vertex shader for L11: reads `BuiltIn::DrawIndex` (`gl_DrawID`) and fetches per-draw color
/// from an SSBO at (set=0, binding=0) bound via `VK_KHR_push_descriptor`.
fn spv_l11_draw_id_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::DrawParameters);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let i32_t = b.type_int(32, 1);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);

    let rta_v4f = b.type_runtime_array(v4f);
    b.decorate(rta_v4f, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let col_st = b.type_struct([rta_v4f]);
    b.decorate(col_st, Decoration::Block, []);
    b.member_decorate(col_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_col_st = b.type_pointer(None, StorageClass::StorageBuffer, col_st);
    let p_col_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let v_cols = b.variable(p_col_st, None, StorageClass::StorageBuffer, None);
    b.decorate(v_cols, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_cols, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_v3 = b.type_pointer(None, StorageClass::Input, v3f);
    let p_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let in_pos = b.variable(p_in_v3, None, StorageClass::Input, None);
    let in_draw_id = b.variable(p_in_i32, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);

    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_draw_id, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::DrawIndex)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let p3 = b.load(v3f, None, in_pos, None, []).unwrap();
    let px = b.composite_extract(f32_t, None, p3, [0]).unwrap();
    let py = b.composite_extract(f32_t, None, p3, [1]).unwrap();
    let pz = b.composite_extract(f32_t, None, p3, [2]).unwrap();
    let p4 = b.composite_construct(v4f, None, [px, py, pz, cf1]).unwrap();
    let did = b.load(i32_t, None, in_draw_id, None, []).unwrap();
    let did_u = b.bitcast(u32_t, None, did).unwrap();
    let cptr = b.access_chain(p_col_v4f, None, v_cols, [c0, did_u]).unwrap();
    let col = b.load(v4f, None, cptr, None, []).unwrap();
    b.store(out_pos, p4, None, []).unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Vertex,
        m,
        "main",
        [v_cols, in_pos, in_draw_id, out_pos, out_col],
    );
    assemble(b)
}

/// Compute shader for L12 Pass 1: workgroup shared memory + subgroup addition writing a 4x4
/// RGBA8 gradient (`[0,0,0,255]`, `[200,0,0,255]`, `[0,100,0,255]`, `[200,100,0,255]` in 2x2)
/// so linear mipmap downsample to 2x2 averages pixel (0,0) to `(100, 50, 0, 255)`.
fn spv_l12_subgroup_lds_comp() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::GroupNonUniform);
    b.capability(Capability::GroupNonUniformArithmetic);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2i = b.type_vector(i32_t, 2);
    let v3u = b.type_vector(u32_t, 3);
    let v4f = b.type_vector(f32_t, 4);

    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let c16_u = b.constant_bit32(u32_t, 16);
    let lds_arr = b.type_array(u32_t, c16_u);
    let p_lds_arr = b.type_pointer(None, StorageClass::Workgroup, lds_arr);
    let p_lds_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_t);
    let v_lds = b.variable(p_lds_arr, None, StorageClass::Workgroup, None);

    let p_lid = b.type_pointer(None, StorageClass::Input, u32_t);
    let v_lid = b.variable(p_lid, None, StorageClass::Input, None);
    b.decorate(v_lid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::LocalInvocationIndex)]);
    let p_gid = b.type_pointer(None, StorageClass::Input, v3u);
    let v_gid = b.variable(p_gid, None, StorageClass::Input, None);
    b.decorate(v_gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0_u = b.constant_bit32(u32_t, 0);
    let c1_u = b.constant_bit32(u32_t, 1);
    let c2_u = b.constant_bit32(u32_t, 2);
    let c3_u = b.constant_bit32(u32_t, 3); // Scope::Subgroup
    let scope_wg = c2_u;
    let sem_wg_barrier = b.constant_bit32(u32_t, 0x108); // AcquireRelease | WorkgroupMemory
    let cf_r_step = b.constant_bit32(f32_t, (200.0f32 / 255.0f32).to_bits());
    let cf_g_step = b.constant_bit32(f32_t, (100.0f32 / 255.0f32).to_bits());
    let cf_zero = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf_one = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let sub_val = c1_u;

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();

    let lid = b.load(u32_t, None, v_lid, None, []).unwrap();
    let gid = b.load(v3u, None, v_gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, gid, [0]).unwrap();
    let gy = b.composite_extract(u32_t, None, gid, [1]).unwrap();

    // Subgroup non-uniform IAdd of 1 across all 16 active lanes -> 16 (used to store/verify LDS barrier)
    let sg_sum = b
        .group_non_uniform_i_add(u32_t, None, c3_u, rspirv::spirv::GroupOperation::Reduce, sub_val, None)
        .unwrap();
    let lds_p = b.access_chain(p_lds_u32, None, v_lds, [lid]).unwrap();
    b.store(lds_p, sg_sum, None, []).unwrap();
    b.control_barrier(scope_wg, scope_wg, sem_wg_barrier).unwrap();
    let lds_p0 = b.access_chain(p_lds_u32, None, v_lds, [c0_u]).unwrap();
    let sg_check = b.load(u32_t, None, lds_p0, None, []).unwrap();
    // Map lane parity inside top-left 2x2 (x&1, y&1) cleanly while blending sg_check != 0 check (alpha=1.0).
    let bx = b.bitwise_and(u32_t, None, gx, c1_u).unwrap();
    let by = b.bitwise_and(u32_t, None, gy, c1_u).unwrap();
    let fx = b.convert_u_to_f(f32_t, None, bx).unwrap();
    let fy = b.convert_u_to_f(f32_t, None, by).unwrap();
    let r = b.f_mul(f32_t, None, fx, cf_r_step).unwrap();
    let g = b.f_mul(f32_t, None, fy, cf_g_step).unwrap();
    // Use sg_check (==16) - 16 == 0 in B channel so DCE keeps the subgroup+LDS path live.
    let c16 = b.constant_bit32(u32_t, 16);
    let b_u = b.i_sub(u32_t, None, sg_check, c16).unwrap();
    let b_f = b.convert_u_to_f(f32_t, None, b_u).unwrap();
    let b_f = b.f_add(f32_t, None, b_f, cf_zero).unwrap();
    let rgba = b.composite_construct(v4f, None, [r, g, b_f, cf_one]).unwrap();

    let stor = b.load(img_t, None, v_img, None, []).unwrap();
    let ix = b.bitcast(i32_t, None, gx).unwrap();
    let iy = b.bitcast(i32_t, None, gy).unwrap();
    let xy = b.composite_construct(v2i, None, [ix, iy]).unwrap();
    b.image_write(stor, xy, rgba, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::GLCompute,
        m,
        "main",
        [v_img, v_lds, v_lid, v_gid],
    );
    b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [4, 4, 1]);
    assemble(b)
}

/// Fragment shader for L12 Pass 3: samples `sampler2D` at explicit LOD 0.0 (from a mip-1 view).
fn spv_l12_sample_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let simg_t = b.type_sampled_image(img_t);
    let p_simg = b.type_pointer(None, StorageClass::UniformConstant, simg_t);
    let v_tex = b.variable(p_simg, None, StorageClass::UniformConstant, None);
    b.decorate(v_tex, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_tex, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in_v2 = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let in_uv = b.variable(p_in_v2, None, StorageClass::Input, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(in_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v2f, None, in_uv, None, []).unwrap();
    let simg = b.load(simg_t, None, v_tex, None, []).unwrap();
    let col = b
        .image_sample_explicit_lod(v4f, None, simg, uv, ImageOperands::LOD, [Operand::IdRef(cf0)])
        .unwrap();
    b.store(out_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_tex, in_uv, out_col]);
    assemble(b)
}

/// Compute post-process for L12 Pass 4: reads pixel (4, 4) of sampled render target and writes
/// packed RGBA8 uvec4 into output buffer alongside timestamp check.
fn spv_l12_postprocess_comp() -> Vec<u8> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v2i = b.type_vector(i32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let v4u = b.type_vector(u32_t, 4);

    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 2, ImageFormat::Rgba8, None);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let rta = b.type_runtime_array(v4u);
    b.decorate(rta, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st = b.type_struct([rta]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_v4u = b.type_pointer(None, StorageClass::StorageBuffer, v4u);
    let v_out = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(v_out, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let ci4 = b.constant_bit32(i32_t, 4);
    let cf255 = b.constant_bit32(f32_t, 255.0f32.to_bits());
    let xy = b.constant_composite(v2i, [ci4, ci4]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let img = b.load(img_t, None, v_img, None, []).unwrap();
    let px = b.image_read(v4f, None, img, xy, None, []).unwrap();
    let mut chans = Vec::with_capacity(4);
    for c in 0..4u32 {
        let f = b.composite_extract(f32_t, None, px, [c]).unwrap();
        let scaled = b.f_mul(f32_t, None, f, cf255).unwrap();
        chans.push(b.convert_f_to_u(u32_t, None, scaled).unwrap());
    }
    let out_v = b.composite_construct(v4u, None, chans).unwrap();
    let ptr = b.access_chain(p_v4u, None, v_out, [c0, c0]).unwrap();
    b.store(ptr, out_v, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_img, v_out]);
    b.execution_mode(m, rspirv::spirv::ExecutionMode::LocalSize, [1, 1, 1]);
    assemble(b)
}

fn run_l9(ctx: &VkCtx) -> Result<(), String> {
    let mut di_props = vk::PhysicalDeviceDescriptorIndexingProperties::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut di_props);
    unsafe { ctx.instance.get_physical_device_properties2(ctx.phys, &mut props2) };
    if di_props.shader_storage_buffer_array_non_uniform_indexing_native == 0
        || di_props.shader_sampled_image_array_non_uniform_indexing_native == 0
    {
        return Err("L9: missing descriptor indexing native properties".into());
    }

    let comp_mod = ctx.create_shader(&spv_l9_descriptor_indexing_comp())?;

    // Partially-bound + variable-descriptor-count layout
    let flags = [
        vk::DescriptorBindingFlags::PARTIALLY_BOUND,
        vk::DescriptorBindingFlags::PARTIALLY_BOUND,
        vk::DescriptorBindingFlags::empty(),
        vk::DescriptorBindingFlags::empty(),
        vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT
            | vk::DescriptorBindingFlags::PARTIALLY_BOUND,
    ];
    let mut bf_ci =
        vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags);
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(8)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(8)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(3)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(4)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default()
        .bindings(&bindings)
        .push_next(&mut bf_ci);
    let dsl = unsafe { ctx.device.create_descriptor_set_layout(&dsl_ci, None) }
        .map_err(|e| format!("L9 dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L9 pl: {e:?}"))?;
    let pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(comp_mod)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L9 pipeline: {e:?}"))?[0];

    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 16,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::SAMPLED_IMAGE,
                        descriptor_count: 8,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::SAMPLER,
                        descriptor_count: 1,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("L9 dp: {e:?}"))?;
    let var_counts = [1u32];
    let mut vdc_ai = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default()
        .descriptor_counts(&var_counts);
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl])
                .push_next(&mut vdc_ai),
        )
    }
    .map_err(|e| format!("L9 alloc ds: {e:?}"))?[0];

    // Two storage buffers in array slots 0 and 2 (slot 1 left unbound!).
    let (in0_buf, in0_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (in2_buf, in2_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(in0_mem, &0x1111_2222u32.to_le_bytes())?;
    ctx.upload_buffer(in2_mem, &0x3333_4444u32.to_le_bytes())?;
    let (out_buf, out_mem) = ctx.alloc_buffer(256, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (idx_buf, idx_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    // Lane 0 -> (buf=0, img=0); Lane 1 -> (buf=2, img=1); Lane 2 -> (buf=99 OOB, img=0); Lane 3 -> (buf=0, img=99 OOB)
    let lane_pairs: [u32; 8] = [0, 0, 2, 1, 99, 0, 0, 99];
    let lane_bytes: Vec<u8> = lane_pairs.iter().flat_map(|w| w.to_le_bytes()).collect();
    ctx.upload_buffer(idx_mem, &lane_bytes)?;

    // Two sampled 2x2 textures uploaded via staging buffer
    let (img0, img0_mem, img0_view) = ctx.alloc_image_2d(
        2,
        2,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (img1, img1_mem, img1_view) = ctx.alloc_image_2d(
        2,
        2,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (stg, stg_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::TRANSFER_SRC)?;
    let px0 = [200u8, 40, 10, 255].repeat(4);
    let px1 = [10u8, 120, 240, 255].repeat(4);
    let mut stg_bytes = px0;
    stg_bytes.extend_from_slice(&px1);
    ctx.upload_buffer(stg_mem, &stg_bytes)?;

    let sampler = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST),
            None,
        )
    }
    .map_err(|e| format!("L9 sampler: {e:?}"))?;

    let bi0 = [vk::DescriptorBufferInfo::default().buffer(in0_buf).offset(0).range(64)];
    let bi2 = [vk::DescriptorBufferInfo::default().buffer(in2_buf).offset(0).range(64)];
    let ii = [
        vk::DescriptorImageInfo::default()
            .image_view(img0_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
        vk::DescriptorImageInfo::default()
            .image_view(img1_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
    ];
    let si = [vk::DescriptorImageInfo::default().sampler(sampler)];
    let bo = [vk::DescriptorBufferInfo::default().buffer(out_buf).offset(0).range(256)];
    let bidx = [vk::DescriptorBufferInfo::default().buffer(idx_buf).offset(0).range(64)];

    unsafe {
        ctx.device.update_descriptor_sets(
            &[
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(0)
                    .dst_array_element(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&bi0),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(0)
                    .dst_array_element(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&bi2),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(1)
                    .dst_array_element(0)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&ii),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(&si),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&bo),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(4)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&bidx),
            ],
            &[],
        );
    }

    ctx.record_and_submit(|cb| {
        let reg0 = [vk::BufferImageCopy::default()
            .buffer_offset(0)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: 2, height: 2, depth: 1 })];
        let reg1 = [vk::BufferImageCopy::default()
            .buffer_offset(16)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: 2, height: 2, depth: 1 })];
        unsafe {
            ctx.device.cmd_copy_buffer_to_image(
                cb,
                stg,
                img0,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &reg0,
            );
            ctx.device.cmd_copy_buffer_to_image(
                cb,
                stg,
                img1,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &reg1,
            );
            ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
            ctx.device.cmd_dispatch(cb, 1, 1, 1);
        }
    })?;

    let raw = ctx.read_buffer(out_mem, 64)?;
    let u: Vec<u32> = raw
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if u[0..4] != [0x1111_2222, 200, 40, 10]
        || u[4..8] != [0x3333_4444, 10, 120, 240]
        || u[8] != 0
        || u[9..12] != [200, 40, 10]
        || u[12] != 0x1111_2222
        || u[13..16] != [0, 0, 0]
    {
        return Err(format!("L9 bindless NonUniform/OOB mismatch: {:?}", &u[0..16]));
    }

    unsafe {
        ctx.device.destroy_sampler(sampler, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(comp_mod, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        for (b, m) in [
            (in0_buf, in0_mem),
            (in2_buf, in2_mem),
            (out_buf, out_mem),
            (idx_buf, idx_mem),
            (stg, stg_mem),
        ] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        for (i, m, v) in [(img0, img0_mem, img0_view), (img1, img1_mem, img1_view)] {
            ctx.device.destroy_image_view(v, None);
            ctx.device.destroy_image(i, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

fn run_l10(ctx: &VkCtx) -> Result<(), String> {
    let props = unsafe { ctx.instance.get_physical_device_properties(ctx.phys) };
    let qfs = unsafe { ctx.instance.get_physical_device_queue_family_properties(ctx.phys) };
    if props.limits.timestamp_compute_and_graphics == 0
        || props.limits.timestamp_period <= 0.0
        || qfs[0].timestamp_valid_bits != 64
    {
        return Err("L10: timestamp limits/queue properties not advertised".into());
    }

    const W: u32 = 32;
    const H: u32 = 32;
    let (col_img, col_mem, col_view) = ctx.alloc_image_2d(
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
    let (dep_img, dep_mem, dep_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH,
    )?;

    let vs_mod = ctx.create_shader(&spv_pos_col_vs())?;
    let fs_mod = ctx.create_shader(&spv_col_fs())?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L10 pl: {e:?}"))?;

    let c_fmts = [vk::Format::R8G8B8A8_UNORM];
    let mut dyn_ren = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&c_fmts)
        .depth_attachment_format(vk::Format::D32_SFLOAT);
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
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS);
    let ba = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let pipe = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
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
                .push_next(&mut dyn_ren)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L10 pipeline: {e:?}"))?[0];

    // Two fullscreen quads: quad 0 at z=0.25 (unoccluded, passes LESS vs 0.5), quad 1 at z=0.75 (occluded)
    let mut verts = Vec::<u8>::new();
    let mut push_quad = |z: f32, col: [f32; 4]| {
        let corners = [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
        for idx in [0usize, 1, 2, 0, 2, 3] {
            for f in [corners[idx].0, corners[idx].1, z, col[0], col[1], col[2], col[3]] {
                verts.extend_from_slice(&f.to_le_bytes());
            }
        }
    };
    push_quad(0.25, [0.0, 1.0, 0.0, 1.0]);
    push_quad(0.75, [1.0, 0.0, 0.0, 1.0]);
    let (vb, vmem) = ctx.alloc_buffer(verts.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(vmem, &verts)?;

    let (copy_buf, copy_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::TRANSFER_DST)?;

    let ts_qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("L10 ts_qp: {e:?}"))?;
    let occ_qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::OCCLUSION)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("L10 occ_qp: {e:?}"))?;

    unsafe { ctx.device.reset_query_pool(ts_qp, 0, 2) };
    let mut probe_ts = [0u64; 2];
    let pre_res = unsafe {
        ctx.device
            .get_query_pool_results(ts_qp, 0, &mut probe_ts, vk::QueryResultFlags::TYPE_64)
    };
    if pre_res != Err(vk::Result::NOT_READY) {
        return Err(format!("L10 expected NOT_READY before submit, got {pre_res:?}"));
    }

    ctx.record_and_submit(|cb| {
        let ca = [vk::RenderingAttachmentInfo::default()
            .image_view(col_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
            })];
        let da = vk::RenderingAttachmentInfo::default()
            .image_view(dep_view)
            .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .clear_value(vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue { depth: 0.5, stencil: 0 },
            });
        let rinfo = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: W, height: H },
            })
            .layer_count(1)
            .color_attachments(&ca)
            .depth_attachment(&da);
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
        unsafe {
            ctx.device.cmd_reset_query_pool(cb, ts_qp, 0, 2);
            ctx.device.cmd_reset_query_pool(cb, occ_qp, 0, 2);
            ctx.device
                .cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, ts_qp, 0);
            ctx.device.cmd_begin_rendering(cb, &rinfo);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            ctx.device
                .cmd_begin_query(cb, occ_qp, 0, vk::QueryControlFlags::PRECISE);
            ctx.device.cmd_draw(cb, 6, 1, 0, 0);
            ctx.device.cmd_end_query(cb, occ_qp, 0);
            ctx.device
                .cmd_begin_query(cb, occ_qp, 1, vk::QueryControlFlags::PRECISE);
            ctx.device.cmd_draw(cb, 6, 1, 6, 0);
            ctx.device.cmd_end_query(cb, occ_qp, 1);
            ctx.device.cmd_end_rendering(cb);
            ctx.device
                .cmd_write_timestamp2(cb, vk::PipelineStageFlags2::ALL_COMMANDS, ts_qp, 1);
            ctx.device.cmd_copy_query_pool_results(
                cb,
                occ_qp,
                0,
                2,
                copy_buf,
                0,
                16,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            );
        }
    })?;

    let mut ts_res = [[0u64; 2]; 2];
    unsafe {
        ctx.device.get_query_pool_results(
            ts_qp,
            0,
            &mut ts_res,
            vk::QueryResultFlags::TYPE_64
                | vk::QueryResultFlags::WITH_AVAILABILITY
                | vk::QueryResultFlags::WAIT,
        )
    }
    .map_err(|e| format!("L10 get ts results: {e:?}"))?;
    if ts_res[0][1] != 1 || ts_res[1][1] != 1 || ts_res[0][0] == 0 || ts_res[1][0] < ts_res[0][0] {
        return Err(format!("L10 invalid timestamps: {ts_res:?}"));
    }

    let mut occ_res = [0u64; 2];
    unsafe {
        ctx.device.get_query_pool_results(
            occ_qp,
            0,
            &mut occ_res,
            vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
        )
    }
    .map_err(|e| format!("L10 get occ results: {e:?}"))?;
    if occ_res[0] != u64::from(W * H) || occ_res[1] != 0 {
        return Err(format!("L10 occlusion expected [{}, 0], got {occ_res:?}", W * H));
    }

    let copied_raw = ctx.read_buffer(copy_mem, 32)?;
    let copied: Vec<u64> = copied_raw
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if copied != [u64::from(W * H), 1, 0, 1] {
        return Err(format!("L10 CopyQueryPoolResults mismatch: {copied:?}"));
    }

    unsafe {
        ctx.device.destroy_query_pool(ts_qp, None);
        ctx.device.destroy_query_pool(occ_qp, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_buffer(vb, None);
        ctx.device.free_memory(vmem, None);
        ctx.device.destroy_buffer(copy_buf, None);
        ctx.device.free_memory(copy_mem, None);
        for (i, m, v) in [(col_img, col_mem, col_view), (dep_img, dep_mem, dep_view)] {
            ctx.device.destroy_image_view(v, None);
            ctx.device.destroy_image(i, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

fn run_l11(ctx: &VkCtx) -> Result<(), String> {
    const W: u32 = 64;
    const H: u32 = 32;
    let (col_img, col_mem, col_view) = ctx.alloc_image_2d(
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

    let vs_mod = ctx.create_shader(&spv_l11_draw_id_vs())?;
    let fs_mod = ctx.create_shader(&spv_col_fs())?;
    let dsl_bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::VERTEX)];
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&dsl_bindings),
            None,
        )
    }
    .map_err(|e| format!("L11 dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L11 pl: {e:?}"))?;

    let c_fmts = [vk::Format::R8G8B8A8_UNORM];
    let mut dyn_ren = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&c_fmts);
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
        .stride(12)
        .input_rate(vk::VertexInputRate::VERTEX)];
    let vattr = [vk::VertexInputAttributeDescription::default()
        .location(0)
        .binding(0)
        .format(vk::Format::R32G32B32_SFLOAT)
        .offset(0)];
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
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default();
    let ba = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let pipe = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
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
                .push_next(&mut dyn_ren)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L11 pipe: {e:?}"))?[0];

    // 3 vertical strips across x=[-1..1]: left [-0.95,-0.4], center [-0.25,0.25], right [0.4,0.95]
    let mut vbytes = Vec::new();
    for &(x0, x1) in &[(-0.95f32, -0.4f32), (-0.25, 0.25), (0.4, 0.95)] {
        for (vx, vy) in [(x0, -0.8f32), (x1, -0.8), (x1, 0.8), (x0, 0.8)] {
            for f in [vx, vy, 0.5f32] {
                vbytes.extend_from_slice(&f.to_le_bytes());
            }
        }
    }
    let indices: [u32; 6] = [0, 1, 2, 0, 2, 3];
    let ibytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
    let (vb, vmem) = ctx.alloc_buffer(vbytes.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(vmem, &vbytes)?;
    let (ib, imem) = ctx.alloc_buffer(ibytes.len() as u64, vk::BufferUsageFlags::INDEX_BUFFER)?;
    ctx.upload_buffer(imem, &ibytes)?;

    // Push-descriptor SSBO: draw 0 -> Red, draw 1 -> Green, draw 2 -> Blue
    let draw_colors: [[f32; 4]; 3] = [
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
    ];
    let cbytes: Vec<u8> = draw_colors
        .iter()
        .flat_map(|c| c.iter())
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let (cbuf, cmem) = ctx.alloc_buffer(cbytes.len() as u64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(cmem, &cbytes)?;

    // 3 VkDrawIndexedIndirectCommand entries (20B each); count_buf = 2 so draw 2 is skipped.
    let mut ind_bytes = Vec::new();
    for draw_i in 0u32..3 {
        let cmd = vk::DrawIndexedIndirectCommand {
            index_count: 6,
            instance_count: 1,
            first_index: 0,
            vertex_offset: (draw_i * 4) as i32,
            first_instance: 0,
        };
        for w in [
            cmd.index_count,
            cmd.instance_count,
            cmd.first_index,
            cmd.vertex_offset as u32,
            cmd.first_instance,
        ] {
            ind_bytes.extend_from_slice(&w.to_le_bytes());
        }
    }
    let (ind_buf, ind_mem) = ctx.alloc_buffer(
        ind_bytes.len() as u64,
        vk::BufferUsageFlags::INDIRECT_BUFFER,
    )?;
    ctx.upload_buffer(ind_mem, &ind_bytes)?;
    let (cnt_buf, cnt_mem) = ctx.alloc_buffer(16, vk::BufferUsageFlags::INDIRECT_BUFFER)?;
    ctx.upload_buffer(cnt_mem, &2u32.to_le_bytes())?;

    ctx.record_and_submit(|cb| {
        let ca = [vk::RenderingAttachmentInfo::default()
            .image_view(col_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
            })];
        let rinfo = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: W, height: H },
            })
            .layer_count(1)
            .color_attachments(&ca);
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
        let push_bi = [vk::DescriptorBufferInfo::default()
            .buffer(cbuf)
            .offset(0)
            .range(cbytes.len() as u64)];
        let push_w = [vk::WriteDescriptorSet::default()
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&push_bi)];
        unsafe {
            ctx.device.cmd_begin_rendering(cb, &rinfo);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.push_desc_ext.cmd_push_descriptor_set(
                cb,
                vk::PipelineBindPoint::GRAPHICS,
                pl,
                0,
                &push_w,
            );
            ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            ctx.device
                .cmd_bind_index_buffer(cb, ib, 0, vk::IndexType::UINT32);
            ctx.device
                .cmd_draw_indexed_indirect_count(cb, ind_buf, 0, cnt_buf, 0, 3, 20);
            ctx.device.cmd_end_rendering(cb);
        }
    })?;

    let raw = ctx.copy_img_to_buf(col_img, W, H, vk::ImageAspectFlags::COLOR, u64::from(W * H * 4))?;
    let px = |x: u32, y: u32| -> &[u8] {
        let o = ((y * W + x) * 4) as usize;
        &raw[o..o + 4]
    };
    let left = px(10, 16); // x ~ -0.68 -> draw 0 (Red)
    let mid = px(32, 16); // x ~ 0.0 -> draw 1 (Green)
    let right = px(54, 16); // x ~ +0.68 -> draw 2 skipped -> Black clear
    if left != [255, 0, 0, 255] || mid != [0, 255, 0, 255] || right != [0, 0, 0, 255] {
        return Err(format!(
            "L11 DrawIndexedIndirectCount+gl_DrawID mismatch: left={left:?} mid={mid:?} right={right:?}"
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        for (b, m) in [
            (vb, vmem),
            (ib, imem),
            (cbuf, cmem),
            (ind_buf, ind_mem),
            (cnt_buf, cnt_mem),
        ] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        ctx.device.destroy_image_view(col_view, None);
        ctx.device.destroy_image(col_img, None);
        ctx.device.free_memory(col_mem, None);
    }
    Ok(())
}

fn run_l12(ctx: &VkCtx) -> Result<(), String> {
    // 4x4 2-mip image: pass 1 compute (LDS+subgroup) writes mip 0, pass 2 LINEAR blit -> mip 1,
    // pass 3 graphics samples mip 1 onto 16x16 RT with timestamps + CopyQueryPoolResults,
    // pass 4 compute post-process extracts pixel into SSBO.
    let (mip_img, mip_mem, mip0_view) = ctx.alloc_image_2d(
        4,
        4,
        2,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::STORAGE
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let mip1_view = unsafe {
        ctx.device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(mip_img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::R8G8B8A8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 1,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                }),
            None,
        )
    }
    .map_err(|e| format!("L12 mip1_view: {e:?}"))?;

    const RW: u32 = 16;
    const RH: u32 = 16;
    let (rt_img, rt_mem, rt_view) = ctx.alloc_image_2d(
        RW,
        RH,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::STORAGE,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let c1_mod = ctx.create_shader(&spv_l12_subgroup_lds_comp())?;
    let vs_mod = ctx.create_shader(&spv_pos_uv_vs())?;
    let fs_mod = ctx.create_shader(&spv_l12_sample_fs())?;
    let c4_mod = ctx.create_shader(&spv_l12_postprocess_comp())?;

    let c1_dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L12 c1_dsl: {e:?}"))?;
    let c1_pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[c1_dsl]),
            None,
        )
    }
    .map_err(|e| format!("L12 c1_pl: {e:?}"))?;
    let c1_pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(c1_mod)
                        .name(c"main"),
                )
                .layout(c1_pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L12 c1_pipe: {e:?}"))?[0];

    let g_dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L12 g_dsl: {e:?}"))?;
    let g_pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[g_dsl]),
            None,
        )
    }
    .map_err(|e| format!("L12 g_pl: {e:?}"))?;

    let c_fmts = [vk::Format::R8G8B8A8_UNORM];
    let mut dyn_ren = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&c_fmts);
    let g_stages = [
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
        .stride(20)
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
            .format(vk::Format::R32G32_SFLOAT)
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
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let ds_st = vk::PipelineDepthStencilStateCreateInfo::default();
    let ba = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let g_pipe = unsafe {
        ctx.device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .stages(&g_stages)
                .vertex_input_state(&vi)
                .input_assembly_state(&ia)
                .viewport_state(&vp_st)
                .rasterization_state(&rs)
                .multisample_state(&ms)
                .depth_stencil_state(&ds_st)
                .color_blend_state(&cb_st)
                .dynamic_state(&dyn_st)
                .layout(g_pl)
                .push_next(&mut dyn_ren)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L12 g_pipe: {e:?}"))?[0];

    let c4_dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L12 c4_dsl: {e:?}"))?;
    let c4_pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[c4_dsl]),
            None,
        )
    }
    .map_err(|e| format!("L12 c4_pl: {e:?}"))?;
    let c4_pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(c4_mod)
                        .name(c"main"),
                )
                .layout(c4_pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("L12 c4_pipe: {e:?}"))?[0];

    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(3)
                .pool_sizes(&[
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_IMAGE,
                        descriptor_count: 2,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                        descriptor_count: 1,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 1,
                    },
                ]),
            None,
        )
    }
    .map_err(|e| format!("L12 dp: {e:?}"))?;
    let sets = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[c1_dsl, g_dsl, c4_dsl]),
        )
    }
    .map_err(|e| format!("L12 alloc sets: {e:?}"))?;

    let sampler = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST),
            None,
        )
    }
    .map_err(|e| format!("L12 sampler: {e:?}"))?;

    // Fullscreen quad sampling UV=(0.25, 0.25) -> mip 1 texel (0,0) across entire 16x16 RT.
    let mut vbytes = Vec::new();
    for (x, y) in [
        (-1.0f32, -1.0f32),
        (1.0, -1.0),
        (1.0, 1.0),
        (-1.0, -1.0),
        (1.0, 1.0),
        (-1.0, 1.0),
    ] {
        for f in [x, y, 0.5f32, 0.25f32, 0.25f32] {
            vbytes.extend_from_slice(&f.to_le_bytes());
        }
    }
    let (vb, vmem) = ctx.alloc_buffer(vbytes.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(vmem, &vbytes)?;
    let (out_buf, out_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (ts_buf, ts_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::TRANSFER_DST)?;

    let ts_qp = unsafe {
        ctx.device.create_query_pool(
            &vk::QueryPoolCreateInfo::default()
                .query_type(vk::QueryType::TIMESTAMP)
                .query_count(2),
            None,
        )
    }
    .map_err(|e| format!("L12 ts_qp: {e:?}"))?;

    let i1 = [vk::DescriptorImageInfo::default()
        .image_view(mip0_view)
        .image_layout(vk::ImageLayout::GENERAL)];
    let ig = [vk::DescriptorImageInfo::default()
        .sampler(sampler)
        .image_view(mip1_view)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    let i4 = [vk::DescriptorImageInfo::default()
        .image_view(rt_view)
        .image_layout(vk::ImageLayout::GENERAL)];
    let b4 = [vk::DescriptorBufferInfo::default().buffer(out_buf).offset(0).range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[
                vk::WriteDescriptorSet::default()
                    .dst_set(sets[0])
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&i1),
                vk::WriteDescriptorSet::default()
                    .dst_set(sets[1])
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&ig),
                vk::WriteDescriptorSet::default()
                    .dst_set(sets[2])
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .image_info(&i4),
                vk::WriteDescriptorSet::default()
                    .dst_set(sets[2])
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&b4),
            ],
            &[],
        );
    }

    ctx.record_and_submit(|cb| {
        let blit_reg = [vk::ImageBlit::default()
            .src_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .src_offsets([
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D { x: 4, y: 4, z: 1 },
            ])
            .dst_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 1,
                base_array_layer: 0,
                layer_count: 1,
            })
            .dst_offsets([
                vk::Offset3D { x: 0, y: 0, z: 0 },
                vk::Offset3D { x: 2, y: 2, z: 1 },
            ])];
        let ca = [vk::RenderingAttachmentInfo::default()
            .image_view(rt_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
            })];
        let rinfo = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: RW, height: RH },
            })
            .layer_count(1)
            .color_attachments(&ca);
        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: RW as f32,
            height: RH as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let sc = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D { width: RW, height: RH },
        }];
        unsafe {
            ctx.device.cmd_reset_query_pool(cb, ts_qp, 0, 2);
            // Pass 1: compute subgroup + LDS -> mip 0
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, c1_pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, c1_pl, 0, &[sets[0]], &[]);
            ctx.device.cmd_dispatch(cb, 1, 1, 1);
            // Pass 2: LINEAR mipmap blit mip 0 -> mip 1
            ctx.device.cmd_blit_image(
                cb,
                mip_img,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                mip_img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &blit_reg,
                vk::Filter::LINEAR,
            );
            // Pass 3: timestamps + dynamic rendering sampling mip 1
            ctx.device
                .cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, ts_qp, 0);
            ctx.device.cmd_begin_rendering(cb, &rinfo);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, g_pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, g_pl, 0, &[sets[1]], &[]);
            ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            ctx.device.cmd_draw(cb, 6, 1, 0, 0);
            ctx.device.cmd_end_rendering(cb);
            ctx.device
                .cmd_write_timestamp2(cb, vk::PipelineStageFlags2::ALL_COMMANDS, ts_qp, 1);
            ctx.device.cmd_copy_query_pool_results(
                cb,
                ts_qp,
                0,
                2,
                ts_buf,
                0,
                16,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            );
            // Pass 4: post-process compute reading sampled target -> out_buf
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, c4_pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, c4_pl, 0, &[sets[2]], &[]);
            ctx.device.cmd_dispatch(cb, 1, 1, 1);
        }
    })?;

    let post_raw = ctx.read_buffer(out_mem, 16)?;
    let rgba: Vec<u32> = post_raw
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if rgba[0].abs_diff(100) > 2 || rgba[1].abs_diff(50) > 2 || rgba[2] > 1 || rgba[3] != 255 {
        return Err(format!(
            "L12 linear mipmap + subgroup/LDS + postprocess expected ~[100,50,0,255], got {rgba:?}"
        ));
    }

    let ts_raw = ctx.read_buffer(ts_mem, 32)?;
    let ts: Vec<u64> = ts_raw
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if ts[1] != 1 || ts[3] != 1 || ts[0] == 0 || ts[2] < ts[0] {
        return Err(format!("L12 timestamp CopyQueryPoolResults invalid: {ts:?}"));
    }

    unsafe {
        ctx.device.destroy_query_pool(ts_qp, None);
        ctx.device.destroy_sampler(sampler, None);
        ctx.device.destroy_pipeline(c1_pipe, None);
        ctx.device.destroy_pipeline(g_pipe, None);
        ctx.device.destroy_pipeline(c4_pipe, None);
        ctx.device.destroy_pipeline_layout(c1_pl, None);
        ctx.device.destroy_pipeline_layout(g_pl, None);
        ctx.device.destroy_pipeline_layout(c4_pl, None);
        ctx.device.destroy_descriptor_set_layout(c1_dsl, None);
        ctx.device.destroy_descriptor_set_layout(g_dsl, None);
        ctx.device.destroy_descriptor_set_layout(c4_dsl, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        for sm in [c1_mod, vs_mod, fs_mod, c4_mod] {
            ctx.device.destroy_shader_module(sm, None);
        }
        for (b, m) in [(vb, vmem), (out_buf, out_mem), (ts_buf, ts_mem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
        ctx.device.destroy_image_view(mip1_view, None);
        ctx.device.destroy_image_view(mip0_view, None);
        ctx.device.destroy_image(mip_img, None);
        ctx.device.free_memory(mip_mem, None);
        ctx.device.destroy_image_view(rt_view, None);
        ctx.device.destroy_image(rt_img, None);
        ctx.device.free_memory(rt_mem, None);
    }
    Ok(())
}

// ── L13: 4× MSAA + Depth + Dynamic Rendering Auto-Resolve + ResolveImage2 ───

fn run_l13(ctx: &VkCtx) -> Result<(), String> {
    const W: u32 = 64;
    const H: u32 = 64;

    let (msaa_img, msaa_mem, msaa_view) = ctx.alloc_image_2d_sampled(
        W,
        H,
        1,
        1,
        vk::SampleCountFlags::TYPE_4,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (depth_img, depth_mem, depth_view) = ctx.alloc_image_2d_sampled(
        W,
        H,
        1,
        1,
        vk::SampleCountFlags::TYPE_4,
        vk::Format::D32_SFLOAT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH,
    )?;
    let (auto_img, auto_mem, auto_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (exp_img, exp_mem, exp_view) = ctx.alloc_image_2d(
        W,
        H,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    // Diagonal triangle spanning (-1,-1), (1,-1), (-1,1) -> upper-left interior red,
    // lower-right exterior black, diagonal pixels resolved with partial coverage.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PosColVtx {
        pos: [f32; 3],
        col: [f32; 4],
    }
    let verts = [
        PosColVtx { pos: [-1.0, -1.0, 0.5], col: [1.0, 0.0, 0.0, 1.0] },
        PosColVtx { pos: [ 1.0, -1.0, 0.5], col: [1.0, 0.0, 0.0, 1.0] },
        PosColVtx { pos: [-1.0,  1.0, 0.5], col: [1.0, 0.0, 0.0, 1.0] },
    ];
    let vbytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            verts.as_ptr() as *const u8,
            std::mem::size_of_val(&verts),
        )
    };
    let (vb, vmem) = ctx.alloc_buffer(vbytes.len() as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
    ctx.upload_buffer(vmem, vbytes)?;

    let vs_mod = ctx.create_shader(&spv_pos_col_vs())?;
    let fs_mod = ctx.create_shader(&spv_col_fs())?;
    let g_pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L13 create_pipeline_layout: {e:?}"))?;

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
    let vp_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_4);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true)
        .depth_write_enable(true)
        .depth_compare_op(vk::CompareOp::LESS_OR_EQUAL);
    let cb_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_state = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cb_att);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dyn_info = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let color_fmts = [vk::Format::R8G8B8A8_UNORM];
    let mut rend_ci = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_fmts)
        .depth_attachment_format(vk::Format::D32_SFLOAT);
    let gpci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_state)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb_state)
        .dynamic_state(&dyn_info)
        .layout(g_pl)
        .push_next(&mut rend_ci);
    let g_pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gpci], None)
    }
    .map_err(|e| format!("L13 create_graphics_pipelines: {e:?}"))?[0];

    ctx.record_and_submit(|cb| {
        let ca = [vk::RenderingAttachmentInfo::default()
            .image_view(msaa_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .resolve_mode(vk::ResolveModeFlags::AVERAGE)
            .resolve_image_view(auto_view)
            .resolve_image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        let da = vk::RenderingAttachmentInfo::default()
            .image_view(depth_view)
            .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::DONT_CARE)
            .clear_value(vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            });
        let rinfo = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: W,
                    height: H,
                },
            })
            .layer_count(1)
            .color_attachments(&ca)
            .depth_attachment(&da);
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
            extent: vk::Extent2D {
                width: W,
                height: H,
            },
        }];
        let exp_reg = [vk::ImageResolve2::default()
            .src_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .dst_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .extent(vk::Extent3D {
                width: W,
                height: H,
                depth: 1,
            })];
        let exp_info = vk::ResolveImageInfo2::default()
            .src_image(msaa_img)
            .src_image_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .dst_image(exp_img)
            .dst_image_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .regions(&exp_reg);
        unsafe {
            ctx.device.cmd_begin_rendering(cb, &rinfo);
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, g_pipe);
            ctx.device.cmd_set_viewport(cb, 0, &vp);
            ctx.device.cmd_set_scissor(cb, 0, &sc);
            ctx.device.cmd_bind_vertex_buffers(cb, 0, &[vb], &[0]);
            ctx.device.cmd_draw(cb, 3, 1, 0, 0);
            ctx.device.cmd_end_rendering(cb);
            ctx.device.cmd_resolve_image2(cb, &exp_info);
        }
    })?;

    let auto_px = ctx.copy_img_to_buf(
        auto_img,
        W,
        H,
        vk::ImageAspectFlags::COLOR,
        u64::from(W * H * 4),
    )?;
    let exp_px = ctx.copy_img_to_buf(
        exp_img,
        W,
        H,
        vk::ImageAspectFlags::COLOR,
        u64::from(W * H * 4),
    )?;
    let px_at = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    let interior = px_at(&auto_px, 4, 4);
    let exterior = px_at(&auto_px, 59, 59);
    if interior != [255, 0, 0, 255] {
        return Err(format!("L13 interior expected [255,0,0,255], got {interior:?}"));
    }
    if exterior != [0, 0, 0, 255] {
        return Err(format!("L13 exterior expected [0,0,0,255], got {exterior:?}"));
    }
    let has_partial = auto_px
        .chunks_exact(4)
        .any(|p| p[0] > 0 && p[0] < 255);
    if !has_partial {
        return Err("L13 expected partial MSAA coverage (0 < R < 255) on diagonal boundary".into());
    }
    if auto_px != exp_px {
        return Err("L13 auto-resolve and explicit vkCmdResolveImage2 outputs differ".into());
    }

    unsafe {
        ctx.device.destroy_pipeline(g_pipe, None);
        ctx.device.destroy_pipeline_layout(g_pl, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_buffer(vb, None);
        ctx.device.free_memory(vmem, None);
        for (i, m, v) in [
            (msaa_img, msaa_mem, msaa_view),
            (depth_img, depth_mem, depth_view),
            (auto_img, auto_mem, auto_view),
            (exp_img, exp_mem, exp_view),
        ] {
            ctx.device.destroy_image_view(v, None);
            ctx.device.destroy_image(i, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

// ── L14: Cross-Thread Vulkan 1.2 Timeline Semaphores (`vkQueueSubmit2`) ────

fn spv_l14_write_const(val: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let rarr = b.type_runtime_array(u32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([rarr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cv = b.constant_bit32(u32_t, val);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let ptr = b.access_chain(p_u32, None, ssbo, [c0, c0]).unwrap();
    b.store(ptr, cv, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [ssbo, gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1u32, 1, 1]);
    assemble(b)
}

fn spv_l14_add_slot(delta: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let rarr = b.type_runtime_array(u32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([rarr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let ssbo = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cdelta = b.constant_bit32(u32_t, delta);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(p_u32, None, ssbo, [c0, c0]).unwrap();
    let p1 = b.access_chain(p_u32, None, ssbo, [c0, c1]).unwrap();
    let x = b.load(u32_t, None, p0, None, []).unwrap();
    let y = b.i_add(u32_t, None, x, cdelta).unwrap();
    b.store(p1, y, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [ssbo, gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1u32, 1, 1]);
    assemble(b)
}

fn run_l14(ctx: &VkCtx) -> Result<(), String> {
    let mut stci = vk::SemaphoreTypeCreateInfo::default()
        .semaphore_type(vk::SemaphoreType::TIMELINE)
        .initial_value(0);
    let tsem = unsafe {
        ctx.device
            .create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut stci), None)
    }
    .map_err(|e| format!("L14 create_semaphore: {e:?}"))?;

    let v0 = unsafe { ctx.device.get_semaphore_counter_value(tsem) }
        .map_err(|e| format!("L14 get_semaphore_counter_value: {e:?}"))?;
    if v0 != 0 {
        return Err(format!("L14 expected initial counter 0, got {v0}"));
    }
    let timeout_res = unsafe {
        ctx.device.wait_semaphores(
            &vk::SemaphoreWaitInfo::default()
                .semaphores(&[tsem])
                .values(&[1]),
            0,
        )
    };
    if timeout_res != Err(vk::Result::TIMEOUT) {
        return Err(format!("L14 expected VK_TIMEOUT for timeout=0, got {timeout_res:?}"));
    }

    let (ssbo, s_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(s_mem, &[0u8; 64])?;

    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L14 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
    }
    .map_err(|e| format!("L14 create_pl: {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 1,
                }]),
            None,
        )
    }
    .map_err(|e| format!("L14 create_dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("L14 alloc_ds: {e:?}"))?[0];
    let dbi = [vk::DescriptorBufferInfo::default()
        .buffer(ssbo)
        .offset(0)
        .range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&dbi)],
            &[],
        );
    }

    let m1 = ctx.create_shader(&spv_l14_write_const(0x1122_3344))?;
    let m2 = ctx.create_shader(&spv_l14_add_slot(0x0011_0022))?;
    let cp_infos = [
        vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(m1)
                    .name(c"main"),
            )
            .layout(pl),
        vk::ComputePipelineCreateInfo::default()
            .stage(
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::COMPUTE)
                    .module(m2)
                    .name(c"main"),
            )
            .layout(pl),
    ];
    let pipes = unsafe {
        ctx.device
            .create_compute_pipelines(vk::PipelineCache::null(), &cp_infos, None)
    }
    .map_err(|e| format!("L14 create_compute_pipelines: {e:?}"))?;

    let cbs = unsafe {
        ctx.device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(ctx.cmd_pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(2),
        )
    }
    .map_err(|e| format!("L14 allocate_command_buffers: {e:?}"))?;
    for (i, pipe) in pipes.iter().copied().enumerate() {
        unsafe {
            ctx.device
                .begin_command_buffer(cbs[i], &vk::CommandBufferBeginInfo::default())
                .map_err(|e| format!("L14 begin cb{i}: {e:?}"))?;
            ctx.device
                .cmd_bind_pipeline(cbs[i], vk::PipelineBindPoint::COMPUTE, pipe);
            ctx.device
                .cmd_bind_descriptor_sets(cbs[i], vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
            ctx.device.cmd_dispatch(cbs[i], 1, 1, 1);
            ctx.device
                .end_command_buffer(cbs[i])
                .map_err(|e| format!("L14 end cb{i}: {e:?}"))?;
        }
    }

    let dev2 = ctx.device.clone();
    let q2 = ctx.queue;
    let cb1 = cbs[0];
    let sem2 = tsem;
    let worker = std::thread::spawn(move || -> Result<(), String> {
        let w = [vk::SemaphoreSubmitInfo::default()
            .semaphore(sem2)
            .value(1)
            .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)];
        let s = [vk::SemaphoreSubmitInfo::default()
            .semaphore(sem2)
            .value(2)
            .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)];
        let c = [vk::CommandBufferSubmitInfo::default().command_buffer(cb1)];
        let si = [vk::SubmitInfo2::default()
            .wait_semaphore_infos(&w)
            .command_buffer_infos(&c)
            .signal_semaphore_infos(&s)];
        unsafe { dev2.queue_submit2(q2, &si, vk::Fence::null()) }
            .map_err(|e| format!("L14 worker queue_submit2: {e:?}"))
    });

    std::thread::sleep(std::time::Duration::from_millis(15));
    unsafe {
        ctx.device
            .signal_semaphore(&vk::SemaphoreSignalInfo::default().semaphore(tsem).value(1))
    }
    .map_err(|e| format!("L14 signal 1: {e:?}"))?;
    worker.join().map_err(|_| "L14 worker panicked".to_string())??;

    unsafe {
        ctx.device.queue_submit2(
            ctx.queue,
            &[vk::SubmitInfo2::default()
                .wait_semaphore_infos(&[vk::SemaphoreSubmitInfo::default()
                    .semaphore(tsem)
                    .value(2)
                    .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)])
                .command_buffer_infos(&[vk::CommandBufferSubmitInfo::default().command_buffer(cbs[1])])
                .signal_semaphore_infos(&[vk::SemaphoreSubmitInfo::default()
                    .semaphore(tsem)
                    .value(3)
                    .stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)])],
            vk::Fence::null(),
        )
    }
    .map_err(|e| format!("L14 pass2 queue_submit2: {e:?}"))?;

    unsafe {
        ctx.device.wait_semaphores(
            &vk::SemaphoreWaitInfo::default()
                .semaphores(&[tsem])
                .values(&[3]),
            5_000_000_000,
        )
    }
    .map_err(|e| format!("L14 wait 3: {e:?}"))?;

    let v3 = unsafe { ctx.device.get_semaphore_counter_value(tsem) }
        .map_err(|e| format!("L14 get counter 3: {e:?}"))?;
    if v3 != 3 {
        return Err(format!("L14 expected final counter 3, got {v3}"));
    }
    let raw = ctx.read_buffer(s_mem, 8)?;
    let slot0 = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let slot1 = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    if slot0 != 0x1122_3344 || slot1 != 0x1133_3366 {
        return Err(format!("L14 expected [0x11223344, 0x11333366], got [{slot0:#x}, {slot1:#x}]"));
    }

    unsafe {
        ctx.device.free_command_buffers(ctx.cmd_pool, &cbs);
        ctx.device.destroy_semaphore(tsem, None);
        for p in pipes {
            ctx.device.destroy_pipeline(p, None);
        }
        ctx.device.destroy_shader_module(m1, None);
        ctx.device.destroy_shader_module(m2, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_buffer(ssbo, None);
        ctx.device.free_memory(s_mem, None);
    }
    Ok(())
}

// ── L15: Shader Int64 + shaderBufferInt64Atomics + Float16 16-bit Storage ────

fn spv_l15_i64_atomics_and_f16() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::Int64);
    b.capability(Capability::Int64Atomics);
    b.capability(Capability::Float16);
    b.capability(Capability::StorageBuffer16BitAccess);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let u64_t = b.type_int(64, 0);
    let f16_t = b.type_float(16, None);
    let f32_t = b.type_float(32, None);
    let uvec3 = b.type_vector(u32_t, 3);

    // Binding 0: u64[] SSBO
    let rarr_u64 = b.type_runtime_array(u64_t);
    b.decorate(rarr_u64, Decoration::ArrayStride, [Operand::LiteralBit32(8)]);
    let st_u64 = b.type_struct([rarr_u64]);
    b.decorate(st_u64, Decoration::Block, []);
    b.member_decorate(st_u64, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_u64 = b.type_pointer(None, StorageClass::StorageBuffer, st_u64);
    let p_u64 = b.type_pointer(None, StorageClass::StorageBuffer, u64_t);
    let ssbo_u64 = b.variable(p_st_u64, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_u64, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_u64, Decoration::Binding, [Operand::LiteralBit32(0)]);

    // Binding 1: f16[] SSBO
    let rarr_f16 = b.type_runtime_array(f16_t);
    b.decorate(rarr_f16, Decoration::ArrayStride, [Operand::LiteralBit32(2)]);
    let st_f16 = b.type_struct([rarr_f16]);
    b.decorate(st_f16, Decoration::Block, []);
    b.member_decorate(st_f16, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st_f16 = b.type_pointer(None, StorageClass::StorageBuffer, st_f16);
    let p_f16 = b.type_pointer(None, StorageClass::StorageBuffer, f16_t);
    let ssbo_f16 = b.variable(p_st_f16, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo_f16, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(ssbo_f16, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let c2 = b.constant_bit32(u32_t, 2);
    let c_add64 = b.constant_bit64(u64_t, 0x10);
    let c_hi64 = b.constant_bit64(u64_t, 5u64 << 32);
    let c_100 = b.constant_bit64(u64_t, 100);
    let c_7 = b.constant_bit64(u64_t, 7);
    let c_scope = b.constant_bit32(u32_t, Scope::Device as u32);
    let c_sem = b.constant_bit32(u32_t, MemorySemantics::empty().bits());
    let cf2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let g = b.load(uvec3, None, gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, g, [0]).unwrap();
    let gx64 = b.u_convert(u64_t, None, gx).unwrap();

    // 64-bit atomic add across 2^32 boundary into u64[0]
    let p_sum = b.access_chain(p_u64, None, ssbo_u64, [c0, c0]).unwrap();
    let old_add = b.atomic_i_add(u64_t, None, p_sum, c_scope, c_sem, c_add64).unwrap();
    let out_idx = b.i_add(u32_t, None, gx, c2).unwrap();
    let p_trace = b.access_chain(p_u64, None, ssbo_u64, [c0, out_idx]).unwrap();
    b.store(p_trace, old_add, None, []).unwrap();

    // 64-bit atomic UMax into u64[1]
    let mul = b.i_mul(u64_t, None, gx64, c_100).unwrap();
    let lo = b.i_add(u64_t, None, mul, c_7).unwrap();
    let cand = b.bitwise_or(u64_t, None, c_hi64, lo).unwrap();
    let p_max = b.access_chain(p_u64, None, ssbo_u64, [c0, c1]).unwrap();
    let _ = b.atomic_u_max(u64_t, None, p_max, c_scope, c_sem, cand).unwrap();

    // Float16 load -> f32 (* 2 + 1) -> f16 store at f16[gx]
    let pf = b.access_chain(p_f16, None, ssbo_f16, [c0, gx]).unwrap();
    let h = b.load(f16_t, None, pf, None, []).unwrap();
    let f = b.f_convert(f32_t, None, h).unwrap();
    let f2 = b.f_mul(f32_t, None, f, cf2).unwrap();
    let f3 = b.f_add(f32_t, None, f2, cf1).unwrap();
    let h_out = b.f_convert(f16_t, None, f3).unwrap();
    b.store(pf, h_out, None, []).unwrap();

    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [ssbo_u64, ssbo_f16, gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [4u32, 1, 1]);
    assemble(b)
}

fn run_l15(ctx: &VkCtx) -> Result<(), String> {
    let (u64_buf, u64_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (f16_buf, f16_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;

    let mut init_u64 = [0u64; 8];
    init_u64[0] = 0x0000_0000_FFFF_FFF0u64;
    init_u64[1] = 0x0000_0002_0000_0001u64;
    let init_u64_bytes: Vec<u8> = init_u64.iter().flat_map(|v| v.to_le_bytes()).collect();
    ctx.upload_buffer(u64_mem, &init_u64_bytes)?;

    // IEEE 754 binary16: 1.5 (0x3E00), -2.0 (0xC000), 4.25 (0x4440), 0.5 (0x3800)
    let init_f16 = [0x3E00u16, 0xC000u16, 0x4440u16, 0x3800u16];
    let init_f16_bytes: Vec<u8> = init_f16.iter().flat_map(|v| v.to_le_bytes()).collect();
    ctx.upload_buffer(f16_mem, &init_f16_bytes)?;

    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L15 create_dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
    }
    .map_err(|e| format!("L15 create_pl: {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 2,
                }]),
            None,
        )
    }
    .map_err(|e| format!("L15 create_dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("L15 alloc_ds: {e:?}"))?[0];
    let b0 = [vk::DescriptorBufferInfo::default()
        .buffer(u64_buf)
        .offset(0)
        .range(64)];
    let b1 = [vk::DescriptorBufferInfo::default()
        .buffer(f16_buf)
        .offset(0)
        .range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&b0),
                vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&b1),
            ],
            &[],
        );
    }

    let cmod = ctx.create_shader(&spv_l15_i64_atomics_and_f16())?;
    let cpipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cmod)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|e| format!("L15 create_compute_pipelines: {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;

    let out_u64_raw = ctx.read_buffer(u64_mem, 48)?;
    let out_u64: Vec<u64> = out_u64_raw
        .chunks_exact(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if out_u64[0] != 0x0000_0001_0000_0030u64 {
        return Err(format!(
            "L15 u64 atomic add crossing 2^32 expected 0x100000030, got {:#x}",
            out_u64[0]
        ));
    }
    if out_u64[1] != 0x0000_0005_0000_0133u64 {
        return Err(format!(
            "L15 u64 atomic max expected 0x500000133, got {:#x}",
            out_u64[1]
        ));
    }
    let out_f16_raw = ctx.read_buffer(f16_mem, 8)?;
    let out_f16: Vec<u16> = out_f16_raw
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    // 1.5*2+1=4.0 (0x4400), -2.0*2+1=-3.0 (0xC200), 4.25*2+1=9.5 (0x48C0), 0.5*2+1=2.0 (0x4000)
    if out_f16 != [0x4400, 0xC200, 0x48C0, 0x4000] {
        return Err(format!(
            "L15 f16 SSBO expected [0x4400, 0xc200, 0x48c0, 0x4000], got {out_f16:#x?}"
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(cpipe, None);
        ctx.device.destroy_shader_module(cmod, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        for (b, m) in [(u64_buf, u64_mem), (f16_buf, f16_mem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

// ── L16: Descriptor Update Templates (DESCRIPTOR_SET + PUSH_DESCRIPTORS_KHR) ──

fn spv_l16_copy_add5() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let uvec3 = b.type_vector(u32_t, 3);
    let rarr = b.type_runtime_array(u32_t);
    b.decorate(rarr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([rarr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_st = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);

    let src = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(src, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(src, Decoration::Binding, [Operand::LiteralBit32(0)]);
    let dst = b.variable(p_st, None, StorageClass::StorageBuffer, None);
    b.decorate(dst, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(dst, Decoration::Binding, [Operand::LiteralBit32(1)]);

    let p_in = b.type_pointer(None, StorageClass::Input, uvec3);
    let gid = b.variable(p_in, None, StorageClass::Input, None);
    b.decorate(gid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::GlobalInvocationId)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c5 = b.constant_bit32(u32_t, 5);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let g = b.load(uvec3, None, gid, None, []).unwrap();
    let gx = b.composite_extract(u32_t, None, g, [0]).unwrap();
    let ps = b.access_chain(p_u32, None, src, [c0, gx]).unwrap();
    let pd = b.access_chain(p_u32, None, dst, [c0, gx]).unwrap();
    let v = b.load(u32_t, None, ps, None, []).unwrap();
    let sum = b.i_add(u32_t, None, v, c5).unwrap();
    b.store(pd, sum, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [src, dst, gid]);
    b.execution_mode(m, ExecutionMode::LocalSize, [4u32, 1, 1]);
    assemble(b)
}

fn run_l16(ctx: &VkCtx) -> Result<(), String> {
    let (src_buf, src_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (dst_buf, dst_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let init_a: Vec<u8> = [10u32, 20, 30, 40].iter().flat_map(|v| v.to_le_bytes()).collect();
    ctx.upload_buffer(src_mem, &init_a)?;
    ctx.upload_buffer(dst_mem, &[0u8; 64])?;

    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE),
    ];
    let dsl_ds = unsafe {
        ctx.device
            .create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
    }
    .map_err(|e| format!("L16 dsl_ds: {e:?}"))?;
    let dsl_push = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&bindings),
            None,
        )
    }
    .map_err(|e| format!("L16 dsl_push: {e:?}"))?;

    let pl_ds = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl_ds]),
            None,
        )
    }
    .map_err(|e| format!("L16 pl_ds: {e:?}"))?;
    let pl_push = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl_push]),
            None,
        )
    }
    .map_err(|e| format!("L16 pl_push: {e:?}"))?;

    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 2,
                }]),
            None,
        )
    }
    .map_err(|e| format!("L16 dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl_ds]),
        )
    }
    .map_err(|e| format!("L16 ds: {e:?}"))?[0];

    #[repr(C)]
    struct TemplateData {
        src: vk::DescriptorBufferInfo,
        dst: vk::DescriptorBufferInfo,
    }
    let entries = [
        vk::DescriptorUpdateTemplateEntry::default()
            .dst_binding(0)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .offset(0)
            .stride(24),
        vk::DescriptorUpdateTemplateEntry::default()
            .dst_binding(1)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .offset(std::mem::size_of::<vk::DescriptorBufferInfo>())
            .stride(24),
    ];
    let tmpl_ds = unsafe {
        ctx.device.create_descriptor_update_template(
            &vk::DescriptorUpdateTemplateCreateInfo::default()
                .descriptor_update_entries(&entries)
                .template_type(vk::DescriptorUpdateTemplateType::DESCRIPTOR_SET)
                .descriptor_set_layout(dsl_ds),
            None,
        )
    }
    .map_err(|e| format!("L16 tmpl_ds: {e:?}"))?;
    let tmpl_push = unsafe {
        ctx.device.create_descriptor_update_template(
            &vk::DescriptorUpdateTemplateCreateInfo::default()
                .descriptor_update_entries(&entries)
                .template_type(vk::DescriptorUpdateTemplateType::PUSH_DESCRIPTORS_KHR)
                .pipeline_bind_point(vk::PipelineBindPoint::COMPUTE)
                .pipeline_layout(pl_push)
                .set(0),
            None,
        )
    }
    .map_err(|e| format!("L16 tmpl_push: {e:?}"))?;

    let cmod = ctx.create_shader(&spv_l16_copy_add5())?;
    let pipes = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[
                vk::ComputePipelineCreateInfo::default()
                    .stage(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::COMPUTE)
                            .module(cmod)
                            .name(c"main"),
                    )
                    .layout(pl_ds),
                vk::ComputePipelineCreateInfo::default()
                    .stage(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::COMPUTE)
                            .module(cmod)
                            .name(c"main"),
                    )
                    .layout(pl_push),
            ],
            None,
        )
    }
    .map_err(|e| format!("L16 pipelines: {e:?}"))?;

    let td = TemplateData {
        src: vk::DescriptorBufferInfo::default()
            .buffer(src_buf)
            .offset(0)
            .range(64),
        dst: vk::DescriptorBufferInfo::default()
            .buffer(dst_buf)
            .offset(0)
            .range(64),
    };
    unsafe {
        ctx.device
            .update_descriptor_set_with_template(ds, tmpl_ds, (&td as *const TemplateData).cast());
    }
    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipes[0]);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl_ds, 0, &[ds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;
    let out1_raw = ctx.read_buffer(dst_mem, 16)?;
    let out1: Vec<u32> = out1_raw
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if out1 != [15, 25, 35, 45] {
        return Err(format!("L16 DESCRIPTOR_SET template expected [15,25,35,45], got {out1:?}"));
    }

    let init_b: Vec<u8> = [100u32, 200, 300, 400]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    ctx.upload_buffer(src_mem, &init_b)?;
    ctx.upload_buffer(dst_mem, &[0u8; 64])?;

    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipes[1]);
        ctx.push_desc_ext.cmd_push_descriptor_set_with_template(
            cb,
            tmpl_push,
            pl_push,
            0,
            (&td as *const TemplateData).cast(),
        );
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;
    let out2_raw = ctx.read_buffer(dst_mem, 16)?;
    let out2: Vec<u32> = out2_raw
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    if out2 != [105, 205, 305, 405] {
        return Err(format!(
            "L16 PUSH_DESCRIPTORS_KHR template expected [105,205,305,405], got {out2:?}"
        ));
    }

    unsafe {
        ctx.device.destroy_descriptor_update_template(tmpl_ds, None);
        ctx.device.destroy_descriptor_update_template(tmpl_push, None);
        for p in pipes {
            ctx.device.destroy_pipeline(p, None);
        }
        ctx.device.destroy_shader_module(cmod, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl_ds, None);
        ctx.device.destroy_pipeline_layout(pl_push, None);
        ctx.device.destroy_descriptor_set_layout(dsl_ds, None);
        ctx.device.destroy_descriptor_set_layout(dsl_push, None);
        for (b, m) in [(src_buf, src_mem), (dst_buf, dst_mem)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
    }
    Ok(())
}

/// Helper: insert a raw SPIR-V instruction in the active function block of `b`.
fn push_inst(
    b: &mut Builder,
    opcode: Op,
    result_type: Option<u32>,
    operands: Vec<Operand>,
) -> u32 {
    let id = b.id();
    let inst = Instruction::new(opcode, result_type, Some(id), operands);
    let func_idx = b.selected_function().expect("selected function");
    let block_idx = b.selected_block().expect("selected block");
    b.module_mut().functions[func_idx].blocks[block_idx]
        .instructions
        .push(inst);
    id
}

/// L17: `vkCmdUpdateBuffer` + `vkCmdClearColorImage` + `vkCmdClearDepthStencilImage` +
/// `vkCmdSetBlendConstants` (`CONSTANT_COLOR` blend) + `vkCmdDispatchBase([2, 1, 0], [2, 2, 1])`.
fn run_l17(ctx: &VkCtx) -> Result<(), String> {
    let (ub_buf, ub_mem) = ctx.alloc_buffer(
        256,
        vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::STORAGE_BUFFER,
    )?;
    ctx.upload_buffer(ub_mem, &vec![0u8; 256])?;
    let payload: [u32; 4] = [0x11223344, 0x55667788, 0x99aabbcc, 0xddeeff00];
    let payload_bytes: Vec<u8> = payload.iter().flat_map(|w| w.to_le_bytes()).collect();
    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_update_buffer(cb, ub_buf, 64, &payload_bytes);
    })?;
    let rb = ctx.read_buffer(ub_mem, 256)?;
    if rb[64..80] != payload_bytes[..] || rb[60..64] != [0; 4] || rb[80..84] != [0; 4] {
        unsafe {
            ctx.device.destroy_buffer(ub_buf, None);
            ctx.device.free_memory(ub_mem, None);
        }
        return Err(format!("L17 UpdateBuffer mismatch: {:?}", &rb[60..84]));
    }

    let (c_img, c_mem, c_view) = ctx.alloc_image_2d(
        16,
        16,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (ds_img, ds_mem, ds_view) = ctx.alloc_image_2d(
        16,
        16,
        1,
        1,
        vk::Format::D24_UNORM_S8_UINT,
        vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
    )?;
    ctx.record_and_submit(|cb| unsafe {
        let cc = vk::ClearColorValue {
            float32: [0.25, 0.5, 0.75, 1.0],
        };
        let cr = [vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: vk::REMAINING_MIP_LEVELS,
            base_array_layer: 0,
            layer_count: vk::REMAINING_ARRAY_LAYERS,
        }];
        ctx.device.cmd_clear_color_image(
            cb,
            c_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &cc,
            &cr,
        );
        let dsc = vk::ClearDepthStencilValue {
            depth: 0.5,
            stencil: 0x3a,
        };
        let dsr = [vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        }];
        ctx.device.cmd_clear_depth_stencil_image(
            cb,
            ds_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &dsc,
            &dsr,
        );
    })?;
    let cleared = ctx.copy_img_to_buf(c_img, 16, 16, vk::ImageAspectFlags::COLOR, 16 * 16 * 4)?;
    let px0 = &cleared[0..4];
    if (px0[0] as i32 - 64).abs() > 2
        || (px0[1] as i32 - 128).abs() > 2
        || (px0[2] as i32 - 191).abs() > 2
        || px0[3] != 255
    {
        return Err(format!("L17 ClearColorImage pixel0={px0:?}"));
    }

    let vs_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let i32_t = b.type_int(32, 1);
        let f32_t = b.type_float(32, None);
        let v4f = b.type_vector(f32_t, 4);
        let p_in_i = b.type_pointer(None, StorageClass::Input, i32_t);
        let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
        let vi = b.variable(p_in_i, None, StorageClass::Input, None);
        b.decorate(vi, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
        let pos = b.variable(p_out_v4, None, StorageClass::Output, None);
        b.decorate(pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let c_m1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
        let c_0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
        let c_1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
        let c_3 = b.constant_bit32(f32_t, 3.0f32.to_bits());
        let p0 = b.constant_composite(v4f, [c_m1, c_m1, c_0, c_1]);
        let p1 = b.constant_composite(v4f, [c_3, c_m1, c_0, c_1]);
        let p2 = b.constant_composite(v4f, [c_m1, c_3, c_0, c_1]);
        let idx = b.load(i32_t, None, vi, None, []).unwrap();
        let bool_t = b.type_bool();
        let one = b.constant_bit32(i32_t, 1);
        let two = b.constant_bit32(i32_t, 2);
        let is1 = b.i_equal(bool_t, None, idx, one).unwrap();
        let is2 = b.i_equal(bool_t, None, idx, two).unwrap();
        let s1 = b.select(v4f, None, is1, p1, p0).unwrap();
        let s2 = b.select(v4f, None, is2, p2, s1).unwrap();
        b.store(pos, s2, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Vertex, m, "main", [vi, pos]);
        assemble(b)
    };
    let fs_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_t = b.type_float(32, None);
        let v4f = b.type_vector(f32_t, 4);
        let p_out = b.type_pointer(None, StorageClass::Output, v4f);
        let out_c = b.variable(p_out, None, StorageClass::Output, None);
        b.decorate(out_c, Decoration::Location, [Operand::LiteralBit32(0)]);
        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
        let white = b.constant_composite(v4f, [c1, c1, c1, c1]);
        b.store(out_c, white, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, m, "main", [out_c]);
        b.execution_mode(m, ExecutionMode::OriginUpperLeft, []);
        assemble(b)
    };
    let vs_mod = ctx.create_shader(&vs_spv)?;
    let fs_mod = ctx.create_shader(&fs_spv)?;
    let pl = unsafe { ctx.device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None) }
        .map_err(|e| format!("create_pipeline_layout: {e:?}"))?;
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
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_arr = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: 16.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc_arr = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D { width: 16, height: 16 },
    }];
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewports(&vp_arr)
        .scissors(&sc_arr);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::CONSTANT_COLOR)
        .dst_color_blend_factor(vk::BlendFactor::ZERO)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::CONSTANT_ALPHA)
        .dst_alpha_blend_factor(vk::BlendFactor::ZERO)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_att);
    let dyn_states = [vk::DynamicState::BLEND_CONSTANTS];
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let mut pr = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&[vk::Format::R8G8B8A8_UNORM]);
    let gp_ci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cb_st)
        .dynamic_state(&dyn_st)
        .layout(pl)
        .push_next(&mut pr);
    let blend_pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None)
    }
    .map_err(|(_, e)| format!("create_graphics_pipelines(L17): {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        let col_att = [vk::RenderingAttachmentInfo::default()
            .image_view(c_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 1.0],
                },
            })];
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 16, height: 16 },
            })
            .layer_count(1)
            .color_attachments(&col_att);
        ctx.device.cmd_begin_rendering(cb, &ri);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, blend_pipe);
        ctx.device
            .cmd_set_blend_constants(cb, &[0.5, 0.25, 0.75, 1.0]);
        ctx.device.cmd_draw(cb, 3, 1, 0, 0);
        ctx.device.cmd_end_rendering(cb);
    })?;
    let blended = ctx.copy_img_to_buf(c_img, 16, 16, vk::ImageAspectFlags::COLOR, 16 * 16 * 4)?;
    let mid = (8 * 16 + 8) * 4;
    let bpx = &blended[mid..mid + 4];
    if (bpx[0] as i32 - 128).abs() > 3
        || (bpx[1] as i32 - 64).abs() > 3
        || (bpx[2] as i32 - 191).abs() > 3
    {
        return Err(format!("L17 blend_constants pixel(8,8)={bpx:?}"));
    }

    let cs_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let v3u = b.type_vector(u32_t, 3);
        let rt_u32 = b.type_runtime_array(u32_t);
        b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let ssbo_st = b.type_struct([rt_u32]);
        b.decorate(ssbo_st, Decoration::Block, []);
        b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
        let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let p_wgid = b.type_pointer(None, StorageClass::Input, v3u);
        let buf_var = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(buf_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(buf_var, Decoration::Binding, [Operand::LiteralBit32(0)]);
        let wg_var = b.variable(p_wgid, None, StorageClass::Input, None);
        b.decorate(wg_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::WorkgroupId)]);
        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let wg = b.load(v3u, None, wg_var, None, []).unwrap();
        let wx = b.composite_extract(u32_t, None, wg, [0]).unwrap();
        let wy = b.composite_extract(u32_t, None, wg, [1]).unwrap();
        let c16 = b.constant_bit32(u32_t, 16);
        let c100 = b.constant_bit32(u32_t, 100);
        let c0 = b.constant_bit32(u32_t, 0);
        let off = b.i_mul(u32_t, None, wx, c16).unwrap();
        let idx = b.i_add(u32_t, None, off, wy).unwrap();
        let val_hi = b.i_mul(u32_t, None, wx, c100).unwrap();
        let val = b.i_add(u32_t, None, val_hi, wy).unwrap();
        let ptr = b.access_chain(p_u32, None, buf_var, [c0, idx]).unwrap();
        b.store(ptr, val, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, m, "main", [buf_var, wg_var]);
        b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);
        assemble(b)
    };
    let cs_mod = ctx.create_shader(&cs_spv)?;
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("create_dsl(L17): {e:?}"))?;
    let cpl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
    }
    .map_err(|e| format!("create_pl(L17): {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 1,
                }]),
            None,
        )
    }
    .map_err(|e| format!("create_dp(L17): {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("alloc_ds(L17): {e:?}"))?[0];
    let cpipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs_mod)
                        .name(c"main"),
                )
                .layout(cpl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("create_compute_pipeline(L17): {e:?}"))?[0];

    ctx.upload_buffer(ub_mem, &vec![0u8; 256])?;
    let dbi = [vk::DescriptorBufferInfo::default()
        .buffer(ub_buf)
        .offset(0)
        .range(256)];
    let wds = [vk::WriteDescriptorSet::default()
        .dst_set(ds)
        .dst_binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .buffer_info(&dbi)];
    unsafe { ctx.device.update_descriptor_sets(&wds, &[]) };
    ctx.record_and_submit(|cb| unsafe {
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, cpl, 0, &[ds], &[]);
        ctx.device.cmd_dispatch_base(cb, 2, 1, 0, 2, 2, 1);
    })?;
    let cs_rb = ctx.read_buffer(ub_mem, 256)?;
    let word = |idx: usize| u32::from_le_bytes(cs_rb[idx * 4..idx * 4 + 4].try_into().unwrap());
    if word(0) != 0
        || word(2 * 16 + 1) != 201
        || word(2 * 16 + 2) != 202
        || word(3 * 16 + 1) != 301
        || word(3 * 16 + 2) != 302
    {
        return Err(format!(
            "L17 DispatchBase mismatch: w0={} w21={} w22={} w31={} w32={}",
            word(0),
            word(2 * 16 + 1),
            word(2 * 16 + 2),
            word(3 * 16 + 1),
            word(3 * 16 + 2),
        ));
    }

    unsafe {
        ctx.device.destroy_pipeline(cpipe, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(cpl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cs_mod, None);
        ctx.device.destroy_pipeline(blend_pipe, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_image_view(c_view, None);
        ctx.device.destroy_image(c_img, None);
        ctx.device.free_memory(c_mem, None);
        ctx.device.destroy_image_view(ds_view, None);
        ctx.device.destroy_image(ds_img, None);
        ctx.device.free_memory(ds_mem, None);
        ctx.device.destroy_buffer(ub_buf, None);
        ctx.device.free_memory(ub_mem, None);
    }
    Ok(())
}

/// L18: Shader `Int8`/`Int16` SSBO load/store + Vulkan 1.3 `OpSDot`/`OpUDot`/`OpSUDot`/
/// `OpSDotAccSat`/`OpUDotAccSat` bit-exact compute check.
fn run_l18(ctx: &VkCtx) -> Result<(), String> {
    let spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.capability(Capability::Int8);
        b.capability(Capability::Int16);
        b.capability(Capability::StorageBuffer8BitAccess);
        b.capability(Capability::StorageBuffer16BitAccess);
        b.capability(Capability::DotProduct);
        b.capability(Capability::DotProductInputAll);
        b.capability(Capability::DotProductInput4x8Bit);
        b.capability(Capability::DotProductInput4x8BitPacked);
        b.extension("SPV_KHR_8bit_storage");
        b.extension("SPV_KHR_16bit_storage");
        b.extension("SPV_KHR_integer_dot_product");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

        let void = b.type_void();
        let u8_t = b.type_int(8, 0);
        let u16_t = b.type_int(16, 0);
        let u32_t = b.type_int(32, 0);
        let i32_t = b.type_int(32, 1);

        let rt_u32 = b.type_runtime_array(u32_t);
        b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let ssbo_u32 = b.type_struct([rt_u32]);
        b.decorate(ssbo_u32, Decoration::Block, []);
        b.member_decorate(ssbo_u32, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_u32);
        let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);

        let rt_u8 = b.type_runtime_array(u8_t);
        b.decorate(rt_u8, Decoration::ArrayStride, [Operand::LiteralBit32(1)]);
        let ssbo_u8 = b.type_struct([rt_u8]);
        b.decorate(ssbo_u8, Decoration::Block, []);
        b.member_decorate(ssbo_u8, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo_u8 = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_u8);
        let p_u8 = b.type_pointer(None, StorageClass::StorageBuffer, u8_t);

        let rt_u16 = b.type_runtime_array(u16_t);
        b.decorate(rt_u16, Decoration::ArrayStride, [Operand::LiteralBit32(2)]);
        let ssbo_u16 = b.type_struct([rt_u16]);
        b.decorate(ssbo_u16, Decoration::Block, []);
        b.member_decorate(ssbo_u16, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo_u16 = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_u16);
        let p_u16 = b.type_pointer(None, StorageClass::StorageBuffer, u16_t);

        let buf_dot = b.variable(p_ssbo_u32, None, StorageClass::StorageBuffer, None);
        b.decorate(buf_dot, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(buf_dot, Decoration::Binding, [Operand::LiteralBit32(0)]);

        let buf_i8 = b.variable(p_ssbo_u8, None, StorageClass::StorageBuffer, None);
        b.decorate(buf_i8, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(buf_i8, Decoration::Binding, [Operand::LiteralBit32(1)]);

        let buf_i16 = b.variable(p_ssbo_u16, None, StorageClass::StorageBuffer, None);
        b.decorate(buf_i16, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(buf_i16, Decoration::Binding, [Operand::LiteralBit32(2)]);

        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let c0 = b.constant_bit32(u32_t, 0);
        let c1 = b.constant_bit32(u32_t, 1);
        let c2 = b.constant_bit32(u32_t, 2);
        let c3 = b.constant_bit32(u32_t, 3);
        let c4 = b.constant_bit32(u32_t, 4);
        let c5 = b.constant_bit32(u32_t, 5);
        let c6 = b.constant_bit32(u32_t, 6);
        let c7 = b.constant_bit32(u32_t, 7);
        let c8 = b.constant_bit32(u32_t, 8);

        let p_in0 = b.access_chain(p_u32, None, buf_dot, [c0, c0]).unwrap();
        let p_in1 = b.access_chain(p_u32, None, buf_dot, [c0, c1]).unwrap();
        let p_in2 = b.access_chain(p_u32, None, buf_dot, [c0, c2]).unwrap();
        let p_in3 = b.access_chain(p_u32, None, buf_dot, [c0, c3]).unwrap();
        let raw0 = b.load(u32_t, None, p_in0, None, []).unwrap();
        let raw1 = b.load(u32_t, None, p_in1, None, []).unwrap();
        let raw2 = b.load(u32_t, None, p_in2, None, []).unwrap();
        let raw3 = b.load(u32_t, None, p_in3, None, []).unwrap();

        let sdot = push_inst(
            &mut b,
            Op::SDot,
            Some(i32_t),
            vec![Operand::IdRef(raw0), Operand::IdRef(raw1), Operand::LiteralBit32(0)],
        );
        let udot = push_inst(
            &mut b,
            Op::UDot,
            Some(u32_t),
            vec![Operand::IdRef(raw2), Operand::IdRef(raw3), Operand::LiteralBit32(0)],
        );
        let sudot = push_inst(
            &mut b,
            Op::SUDot,
            Some(i32_t),
            vec![Operand::IdRef(raw0), Operand::IdRef(raw2), Operand::LiteralBit32(0)],
        );
        let acc_s = b.constant_bit32(i32_t, (i32::MAX - 10) as u32);
        let sdot_sat = push_inst(
            &mut b,
            Op::SDotAccSat,
            Some(i32_t),
            vec![
                Operand::IdRef(raw0),
                Operand::IdRef(raw1),
                Operand::IdRef(acc_s),
                Operand::LiteralBit32(0),
            ],
        );
        let acc_u = b.constant_bit32(u32_t, u32::MAX - 50);
        let udot_sat = push_inst(
            &mut b,
            Op::UDotAccSat,
            Some(u32_t),
            vec![
                Operand::IdRef(raw2),
                Operand::IdRef(raw3),
                Operand::IdRef(acc_u),
                Operand::LiteralBit32(0),
            ],
        );

        let sdot_u = b.bitcast(u32_t, None, sdot).unwrap();
        let sudot_u = b.bitcast(u32_t, None, sudot).unwrap();
        let sdot_sat_u = b.bitcast(u32_t, None, sdot_sat).unwrap();
        let po4 = b.access_chain(p_u32, None, buf_dot, [c0, c4]).unwrap();
        let po5 = b.access_chain(p_u32, None, buf_dot, [c0, c5]).unwrap();
        let po6 = b.access_chain(p_u32, None, buf_dot, [c0, c6]).unwrap();
        let po7 = b.access_chain(p_u32, None, buf_dot, [c0, c7]).unwrap();
        let po8 = b.access_chain(p_u32, None, buf_dot, [c0, c8]).unwrap();
        b.store(po4, sdot_u, None, []).unwrap();
        b.store(po5, udot, None, []).unwrap();
        b.store(po6, sudot_u, None, []).unwrap();
        b.store(po7, sdot_sat_u, None, []).unwrap();
        b.store(po8, udot_sat, None, []).unwrap();

        let p8_in = b.access_chain(p_u8, None, buf_i8, [c0, c0]).unwrap();
        let p8_out = b.access_chain(p_u8, None, buf_i8, [c0, c1]).unwrap();
        let v8 = b.load(u8_t, None, p8_in, None, []).unwrap();
        let c8_add = b.constant_bit32(u8_t, 0x11);
        let v8_res = b.i_add(u8_t, None, v8, c8_add).unwrap();
        b.store(p8_out, v8_res, None, []).unwrap();

        let p16_in = b.access_chain(p_u16, None, buf_i16, [c0, c0]).unwrap();
        let p16_out = b.access_chain(p_u16, None, buf_i16, [c0, c1]).unwrap();
        let v16 = b.load(u16_t, None, p16_in, None, []).unwrap();
        let c16_add = b.constant_bit32(u16_t, 0x0102);
        let v16_res = b.i_add(u16_t, None, v16, c16_add).unwrap();
        b.store(p16_out, v16_res, None, []).unwrap();

        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, m, "main", [buf_dot, buf_i8, buf_i16]);
        b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);
        assemble(b)
    };

    let (b_dot, m_dot) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (b_8, m_8) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let (b_16, m_16) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;

    let mut dot_in = [0u32; 16];
    dot_in[0] = u32::from_le_bytes([-1i8 as u8, 2u8, -3i8 as u8, 4u8]);
    dot_in[1] = u32::from_le_bytes([10u8, 20u8, 30u8, 40u8]);
    dot_in[2] = u32::from_le_bytes([10u8, 20u8, 30u8, 40u8]);
    dot_in[3] = u32::from_le_bytes([1u8, 2u8, 3u8, 4u8]);
    let dot_bytes: Vec<u8> = dot_in.iter().flat_map(|w| w.to_le_bytes()).collect();
    ctx.upload_buffer(m_dot, &dot_bytes)?;
    let mut b8_init = vec![0u8; 64];
    b8_init[0] = 0x49;
    ctx.upload_buffer(m_8, &b8_init)?;
    let mut b16_init = vec![0u8; 64];
    b16_init[0..2].copy_from_slice(&0x1122u16.to_le_bytes());
    ctx.upload_buffer(m_16, &b16_init)?;

    let cmod = ctx.create_shader(&spv)?;
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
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
            ]),
            None,
        )
    }
    .map_err(|e| format!("create_dsl(L18): {e:?}"))?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
    }
    .map_err(|e| format!("create_pl(L18): {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 3,
                }]),
            None,
        )
    }
    .map_err(|e| format!("create_dp(L18): {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("alloc_ds(L18): {e:?}"))?[0];
    let info_dot = [vk::DescriptorBufferInfo::default().buffer(b_dot).offset(0).range(64)];
    let info_8 = [vk::DescriptorBufferInfo::default().buffer(b_8).offset(0).range(64)];
    let info_16 = [vk::DescriptorBufferInfo::default().buffer(b_16).offset(0).range(64)];
    let wds = [
        vk::WriteDescriptorSet::default()
            .dst_set(ds)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info_dot),
        vk::WriteDescriptorSet::default()
            .dst_set(ds)
            .dst_binding(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info_8),
        vk::WriteDescriptorSet::default()
            .dst_set(ds)
            .dst_binding(2)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&info_16),
    ];
    unsafe { ctx.device.update_descriptor_sets(&wds, &[]) };
    let pipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cmod)
                        .name(c"main"),
                )
                .layout(pl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("create_compute_pipeline(L18): {e:?}"))?[0];
    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipe);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;

    let rb_dot = ctx.read_buffer(m_dot, 64)?;
    let dw = |i: usize| u32::from_le_bytes(rb_dot[i * 4..i * 4 + 4].try_into().unwrap());
    let rb_8 = ctx.read_buffer(m_8, 8)?;
    let rb_16 = ctx.read_buffer(m_16, 8)?;
    let v16_out = u16::from_le_bytes([rb_16[2], rb_16[3]]);
    unsafe {
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_shader_module(cmod, None);
        for (b, m) in [(b_dot, m_dot), (b_8, m_8), (b_16, m_16)] {
            ctx.device.destroy_buffer(b, None);
            ctx.device.free_memory(m, None);
        }
    }
    if dw(4) != 100
        || dw(5) != 300
        || dw(6) != 100
        || dw(7) != i32::MAX as u32
        || dw(8) != u32::MAX
        || rb_8[1] != 0x5a
        || v16_out != 0x1224
    {
        return Err(format!(
            "L18 mismatch: sdot={} udot={} sudot={} ssat={} usat={} i8=0x{:x} i16=0x{:x}",
            dw(4),
            dw(5),
            dw(6),
            dw(7),
            dw(8),
            rb_8[1],
            v16_out
        ));
    }
    Ok(())
}

/// L19: Graphics `logicOp = XOR` + `multiDrawIndirect` (`drawCount = 2`, distinct `firstInstance`) +
/// vertex SSBO atomic + fragment `OpTerminateInvocation` + compute `ZeroInitializeWorkgroupMemory`.
fn run_l19(ctx: &VkCtx) -> Result<(), String> {
    let vs_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let i32_t = b.type_int(32, 1);
        let bool_t = b.type_bool();
        let f32_t = b.type_float(32, None);
        let v4f = b.type_vector(f32_t, 4);
        let rt_u32 = b.type_runtime_array(u32_t);
        b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let ssbo_st = b.type_struct([rt_u32]);
        b.decorate(ssbo_st, Decoration::Block, []);
        b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
        let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let p_in_i = b.type_pointer(None, StorageClass::Input, i32_t);
        let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

        let buf_var = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(buf_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(buf_var, Decoration::Binding, [Operand::LiteralBit32(0)]);
        let vi_var = b.variable(p_in_i, None, StorageClass::Input, None);
        b.decorate(vi_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
        let ii_var = b.variable(p_in_i, None, StorageClass::Input, None);
        b.decorate(ii_var, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::InstanceIndex)]);
        let pos = b.variable(p_out_v4, None, StorageClass::Output, None);
        b.decorate(pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);

        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let c0 = b.constant_bit32(u32_t, 0);
        let c1_u = b.constant_bit32(u32_t, 1);
        let dev_scope = b.constant_bit32(u32_t, Scope::Device as u32);
        let sem_none = b.constant_bit32(u32_t, MemorySemantics::empty().bits());
        let ptr0 = b.access_chain(p_u32, None, buf_var, [c0, c0]).unwrap();
        let inst_id = b.load(i32_t, None, ii_var, None, []).unwrap();
        let c7 = b.constant_bit32(i32_t, 7);
        let is_7 = b.i_equal(bool_t, None, inst_id, c7).unwrap();
        let blk_then = b.id();
        let blk_else = b.id();
        let blk_merge = b.id();
        b.selection_merge(blk_merge, rspirv::spirv::SelectionControl::NONE)
            .unwrap();
        b.branch_conditional(is_7, blk_then, blk_else, []).unwrap();

        b.begin_block(Some(blk_then)).unwrap();
        let _old = b
            .atomic_i_add(u32_t, None, ptr0, dev_scope, sem_none, c1_u)
            .unwrap();
        let cm1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());
        let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
        let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
        let cf3 = b.constant_bit32(f32_t, 3.0f32.to_bits());
        let p0 = b.constant_composite(v4f, [cm1, cm1, cf0, cf1]);
        let p1 = b.constant_composite(v4f, [cf3, cm1, cf0, cf1]);
        let p2 = b.constant_composite(v4f, [cm1, cf3, cf0, cf1]);
        let vid = b.load(i32_t, None, vi_var, None, []).unwrap();
        let ci1 = b.constant_bit32(i32_t, 1);
        let ci2 = b.constant_bit32(i32_t, 2);
        let eq1 = b.i_equal(bool_t, None, vid, ci1).unwrap();
        let s1 = b.select(v4f, None, eq1, p1, p0).unwrap();
        let eq2 = b.i_equal(bool_t, None, vid, ci2).unwrap();
        let s2 = b.select(v4f, None, eq2, p2, s1).unwrap();
        b.store(pos, s2, None, []).unwrap();
        b.branch(blk_merge).unwrap();

        b.begin_block(Some(blk_else)).unwrap();
        let cm9 = b.constant_bit32(f32_t, (-9.0f32).to_bits());
        let cf1_e = b.constant_bit32(f32_t, 1.0f32.to_bits());
        let off = b.constant_composite(v4f, [cm9, cm9, cm9, cf1_e]);
        b.store(pos, off, None, []).unwrap();
        b.branch(blk_merge).unwrap();

        b.begin_block(Some(blk_merge)).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Vertex, m, "main", [buf_var, vi_var, ii_var, pos]);
        assemble(b)
    };

    let fs_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.extension("SPV_KHR_terminate_invocation");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32_t = b.type_float(32, None);
        let v4f = b.type_vector(f32_t, 4);
        let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
        let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
        let fc = b.variable(p_in_v4, None, StorageClass::Input, None);
        b.decorate(fc, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::FragCoord)]);
        let out_c = b.variable(p_out_v4, None, StorageClass::Output, None);
        b.decorate(out_c, Decoration::Location, [Operand::LiteralBit32(0)]);
        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let coord = b.load(v4f, None, fc, None, []).unwrap();
        let fx = b.composite_extract(f32_t, None, coord, [0]).unwrap();
        let c16 = b.constant_bit32(f32_t, 16.0f32.to_bits());
        let bool_t = b.type_bool();
        let kill = b.f_ord_less_than(bool_t, None, fx, c16).unwrap();
        let blk_k = b.id();
        let blk_keep = b.id();
        b.selection_merge(blk_keep, rspirv::spirv::SelectionControl::NONE)
            .unwrap();
        b.branch_conditional(kill, blk_k, blk_keep, []).unwrap();
        b.begin_block(Some(blk_k)).unwrap();
        b.terminate_invocation().unwrap();
        b.begin_block(Some(blk_keep)).unwrap();
        let c1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
        let white = b.constant_composite(v4f, [c1, c1, c1, c1]);
        b.store(out_c, white, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::Fragment, m, "main", [fc, out_c]);
        b.execution_mode(m, ExecutionMode::OriginUpperLeft, []);
        assemble(b)
    };

    let (vs_buf, vs_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(vs_mem, &vec![0u8; 64])?;
    let (ind_buf, ind_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::INDIRECT_BUFFER)?;
    let draws: [vk::DrawIndirectCommand; 2] = [
        vk::DrawIndirectCommand {
            vertex_count: 3,
            instance_count: 1,
            first_vertex: 0,
            first_instance: 5,
        },
        vk::DrawIndirectCommand {
            vertex_count: 3,
            instance_count: 1,
            first_vertex: 0,
            first_instance: 7,
        },
    ];
    let ind_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            draws.as_ptr() as *const u8,
            std::mem::size_of_val(&draws),
        )
    };
    ctx.upload_buffer(ind_mem, ind_bytes)?;

    let (img, imem, view) = ctx.alloc_image_2d(
        32,
        32,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::VERTEX),
            ]),
            None,
        )
    }
    .map_err(|e| format!("create_dsl(L19): {e:?}"))?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]), None)
    }
    .map_err(|e| format!("create_pl(L19): {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 1,
                }]),
            None,
        )
    }
    .map_err(|e| format!("create_dp(L19): {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("alloc_ds(L19): {e:?}"))?[0];
    let dbi = [vk::DescriptorBufferInfo::default().buffer(vs_buf).offset(0).range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&dbi)],
            &[],
        );
    }

    let vs_mod = ctx.create_shader(&vs_spv)?;
    let fs_mod = ctx.create_shader(&fs_spv)?;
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
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_arr = [vk::Viewport {
        x: 0.0,
        y: 0.0,
        width: 32.0,
        height: 32.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let sc_arr = [vk::Rect2D {
        offset: vk::Offset2D { x: 0, y: 0 },
        extent: vk::Extent2D { width: 32, height: 32 },
    }];
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewports(&vp_arr)
        .scissors(&sc_arr);
    let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
    let ms = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_att = [vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default()
        .logic_op_enable(true)
        .logic_op(vk::LogicOp::XOR)
        .attachments(&blend_att);
    let mut pr = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&[vk::Format::R8G8B8A8_UNORM]);
    let gp_ci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .color_blend_state(&cb_st)
        .layout(pl)
        .push_next(&mut pr);
    let gpipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None)
    }
    .map_err(|(_, e)| format!("create_graphics_pipelines(L19): {e:?}"))?[0];

    ctx.record_and_submit(|cb| unsafe {
        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [1.0, 0.0, 1.0, 0.0],
                },
            })];
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 32, height: 32 },
            })
            .layer_count(1)
            .color_attachments(&att);
        ctx.device.cmd_begin_rendering(cb, &ri);
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, pl, 0, &[ds], &[]);
        ctx.device
            .cmd_draw_indirect(cb, ind_buf, 0, 2, std::mem::size_of::<vk::DrawIndirectCommand>() as u32);
        ctx.device.cmd_end_rendering(cb);
    })?;

    let rb_img = ctx.copy_img_to_buf(img, 32, 32, vk::ImageAspectFlags::COLOR, 32 * 32 * 4)?;
    let rb_vs = ctx.read_buffer(vs_mem, 16)?;
    let vs_cnt = u32::from_le_bytes(rb_vs[0..4].try_into().unwrap());
    let left_px = &rb_img[(16 * 32 + 4) * 4..(16 * 32 + 4) * 4 + 4];
    let right_px = &rb_img[(16 * 32 + 24) * 4..(16 * 32 + 24) * 4 + 4];

    let cs_lds_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let u32_t = b.type_int(32, 0);
        let c64 = b.constant_bit32(u32_t, 64);
        let arr64 = b.type_array(u32_t, c64);
        let p_wg_arr = b.type_pointer(None, StorageClass::Workgroup, arr64);
        let p_wg_u32 = b.type_pointer(None, StorageClass::Workgroup, u32_t);
        let lds_var = b.variable(p_wg_arr, None, StorageClass::Workgroup, None);
        let rt_u32 = b.type_runtime_array(u32_t);
        b.decorate(rt_u32, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
        let ssbo_st = b.type_struct([rt_u32]);
        b.decorate(ssbo_st, Decoration::Block, []);
        b.member_decorate(ssbo_st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
        let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_st);
        let p_ssbo_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
        let out_var = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
        b.decorate(out_var, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
        b.decorate(out_var, Decoration::Binding, [Operand::LiteralBit32(0)]);
        let p_lid = b.type_pointer(None, StorageClass::Input, u32_t);
        let lid_var = b.variable(p_lid, None, StorageClass::Input, None);
        b.decorate(
            lid_var,
            Decoration::BuiltIn,
            [Operand::BuiltIn(BuiltIn::LocalInvocationIndex)],
        );
        let fn_t = b.type_function(void, []);
        let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        let c0 = b.constant_bit32(u32_t, 0);
        let lid = b.load(u32_t, None, lid_var, None, []).unwrap();
        let p_src = b.access_chain(p_wg_u32, None, lds_var, [lid]).unwrap();
        let z = b.load(u32_t, None, p_src, None, []).unwrap();
        let p_dst = b.access_chain(p_ssbo_u32, None, out_var, [c0, lid]).unwrap();
        b.store(p_dst, z, None, []).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(
            ExecutionModel::GLCompute,
            m,
            "main",
            [lds_var, out_var, lid_var],
        );
        b.execution_mode(m, ExecutionMode::LocalSize, [64, 1, 1]);
        assemble(b)
    };
    let (lds_buf, lds_mem) = ctx.alloc_buffer(256, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(lds_mem, &vec![0xaau8; 256])?;
    let cdsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ]),
            None,
        )
    }
    .map_err(|e| format!("create_dsl(L19 lds): {e:?}"))?;
    let cpl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[cdsl]), None)
    }
    .map_err(|e| format!("create_pl(L19 lds): {e:?}"))?;
    let cdp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: 1,
                }]),
            None,
        )
    }
    .map_err(|e| format!("create_dp(L19 lds): {e:?}"))?;
    let cds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(cdp)
                .set_layouts(&[cdsl]),
        )
    }
    .map_err(|e| format!("alloc_ds(L19 lds): {e:?}"))?[0];
    let lds_dbi = [vk::DescriptorBufferInfo::default().buffer(lds_buf).offset(0).range(256)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(cds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&lds_dbi)],
            &[],
        );
    }
    let cs_mod = ctx.create_shader(&cs_lds_spv)?;
    let cpipe = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[vk::ComputePipelineCreateInfo::default()
                .stage(
                    vk::PipelineShaderStageCreateInfo::default()
                        .stage(vk::ShaderStageFlags::COMPUTE)
                        .module(cs_mod)
                        .name(c"main"),
                )
                .layout(cpl)],
            None,
        )
    }
    .map_err(|(_, e)| format!("create_compute_pipeline(L19 lds): {e:?}"))?[0];
    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, cpl, 0, &[cds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
    })?;
    let lds_rb = ctx.read_buffer(lds_mem, 256)?;

    unsafe {
        ctx.device.destroy_pipeline(cpipe, None);
        ctx.device.destroy_shader_module(cs_mod, None);
        ctx.device.destroy_descriptor_pool(cdp, None);
        ctx.device.destroy_pipeline_layout(cpl, None);
        ctx.device.destroy_descriptor_set_layout(cdsl, None);
        ctx.device.destroy_buffer(lds_buf, None);
        ctx.device.free_memory(lds_mem, None);
        ctx.device.destroy_pipeline(gpipe, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_mod, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_image_view(view, None);
        ctx.device.destroy_image(img, None);
        ctx.device.free_memory(imem, None);
        ctx.device.destroy_buffer(vs_buf, None);
        ctx.device.free_memory(vs_mem, None);
        ctx.device.destroy_buffer(ind_buf, None);
        ctx.device.free_memory(ind_mem, None);
    }

    if vs_cnt != 3 || left_px != [255, 0, 255, 0] || right_px != [0, 255, 0, 255] {
        return Err(format!(
            "L19 gfx mismatch: vs_cnt={vs_cnt} left={left_px:?} right={right_px:?}"
        ));
    }
    if lds_rb.iter().any(|&b| b != 0) {
        return Err("L19 ZeroInitializeWorkgroupMemory did not clear LDS".to_string());
    }
    Ok(())
}

/// L20: Atrium Surface (`vkCreateAtriumSurfaceEXT`) -> `vkCreateSwapchainKHR` (64x64) ->
/// acquire -> render + signal semaphore -> `vkQueuePresentKHR` -> readback verify ->
/// recreate via `oldSwapchain` (128x128) -> destroy `oldSwapchain` -> render -> present -> verify.
fn run_l20(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.has_swapchain {
        return Err("VK_KHR_swapchain not advertised on device".to_string());
    }
    type FnCreateAtriumSurface = unsafe extern "C" fn(
        vk::Instance,
        *const std::ffi::c_void,
        *const std::ffi::c_void,
        *mut vk::SurfaceKHR,
    ) -> vk::Result;
    let create_surf_ptr = unsafe {
        ctx._entry
            .get_instance_proc_addr(ctx.instance.handle(), c"vkCreateAtriumSurfaceEXT".as_ptr())
    }
    .ok_or("missing vkCreateAtriumSurfaceEXT")?;
    let create_surf: FnCreateAtriumSurface = unsafe { std::mem::transmute(create_surf_ptr) };
    let mut surface = vk::SurfaceKHR::null();
    let surf_ci: [u32; 6] = [1000230000, 0, 0, 0, 0, 42];
    let sr = unsafe {
        create_surf(
            ctx.instance.handle(),
            surf_ci.as_ptr().cast(),
            std::ptr::null(),
            &mut surface,
        )
    };
    if sr != vk::Result::SUCCESS {
        return Err(format!("vkCreateAtriumSurfaceEXT: {sr:?}"));
    }

    let surf_ext = khr_surface::Instance::new(&ctx._entry, &ctx.instance);
    let sc_ext = khr_swapchain::Device::new(&ctx.instance, &ctx.device);

    let sc1 = unsafe {
        sc_ext.create_swapchain(
            &vk::SwapchainCreateInfoKHR::default()
                .surface(surface)
                .min_image_count(2)
                .image_format(vk::Format::R8G8B8A8_UNORM)
                .image_extent(vk::Extent2D { width: 64, height: 64 })
                .image_array_layers(1)
                .image_usage(
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                ),
            None,
        )
    }
    .map_err(|e| format!("create_swapchain(64): {e:?}"))?;
    let imgs1 = unsafe { sc_ext.get_swapchain_images(sc1) }
        .map_err(|e| format!("get_swapchain_images(1): {e:?}"))?;
    let acq_sem = unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
        .map_err(|e| format!("create_semaphore(acq): {e:?}"))?;
    let ren_sem = unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
        .map_err(|e| format!("create_semaphore(ren): {e:?}"))?;

    let render_and_present = |sc: vk::SwapchainKHR,
                              imgs: &[vk::Image],
                              w: u32,
                              h: u32,
                              clear_rgba: [f32; 4]|
     -> Result<Vec<u8>, String> {
        let (idx, _) = unsafe { sc_ext.acquire_next_image(sc, u64::MAX, acq_sem, vk::Fence::null()) }
            .map_err(|e| format!("acquire_next_image: {e:?}"))?;
        let img = imgs[idx as usize];
        let view = unsafe {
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
        .map_err(|e| format!("create_image_view(sc): {e:?}"))?;

        let cb = unsafe {
            ctx.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(ctx.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|e| format!("alloc_cb(L20): {e:?}"))?[0];
        unsafe {
            ctx.device.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(|e| format!("begin_cb(L20): {e:?}"))?;
        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue {
                color: vk::ClearColorValue { float32: clear_rgba },
            })];
        let ri = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: w, height: h },
            })
            .layer_count(1)
            .color_attachments(&att);
        unsafe {
            ctx.device.cmd_begin_rendering(cb, &ri);
            ctx.device.cmd_end_rendering(cb);
            ctx.device.end_command_buffer(cb)
        }
        .map_err(|e| format!("end_cb(L20): {e:?}"))?;

        let wait_sems = [acq_sem];
        let sig_sems = [ren_sem];
        let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let cbs = [cb];
        unsafe {
            ctx.device.queue_submit(
                ctx.queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&wait_sems)
                    .wait_dst_stage_mask(&stages)
                    .command_buffers(&cbs)
                    .signal_semaphores(&sig_sems)],
                vk::Fence::null(),
            )
        }
        .map_err(|e| format!("queue_submit(L20): {e:?}"))?;
        unsafe {
            sc_ext.queue_present(
                ctx.queue,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&sig_sems)
                    .swapchains(&[sc])
                    .image_indices(&[idx]),
            )
        }
        .map_err(|e| format!("queue_present(L20): {e:?}"))?;

        let rb = ctx.copy_img_to_buf(
            img,
            w,
            h,
            vk::ImageAspectFlags::COLOR,
            u64::from(w) * u64::from(h) * 4,
        )?;
        unsafe {
            ctx.device.free_command_buffers(ctx.cmd_pool, &cbs);
            ctx.device.destroy_image_view(view, None);
        }
        Ok(rb)
    };

    let rb1 = render_and_present(sc1, &imgs1, 64, 64, [0.0, 1.0, 0.0, 1.0])?;
    if &rb1[0..4] != [0, 255, 0, 255] {
        return Err(format!("L20 frame1 pixel0={:?}", &rb1[0..4]));
    }

    let sc2 = unsafe {
        sc_ext.create_swapchain(
            &vk::SwapchainCreateInfoKHR::default()
                .surface(surface)
                .min_image_count(2)
                .image_format(vk::Format::R8G8B8A8_UNORM)
                .image_extent(vk::Extent2D {
                    width: 128,
                    height: 128,
                })
                .image_array_layers(1)
                .image_usage(
                    vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
                )
                .old_swapchain(sc1),
            None,
        )
    }
    .map_err(|e| format!("create_swapchain(128): {e:?}"))?;
    unsafe { sc_ext.destroy_swapchain(sc1, None) };
    let imgs2 = unsafe { sc_ext.get_swapchain_images(sc2) }
        .map_err(|e| format!("get_swapchain_images(2): {e:?}"))?;
    let rb2 = render_and_present(sc2, &imgs2, 128, 128, [0.0, 0.0, 1.0, 1.0])?;
    unsafe {
        sc_ext.destroy_swapchain(sc2, None);
        ctx.device.destroy_semaphore(acq_sem, None);
        ctx.device.destroy_semaphore(ren_sem, None);
        surf_ext.destroy_surface(surface, None);
    }
    let last_px = (128 * 128 - 1) * 4;
    if &rb2[0..4] != [0, 0, 255, 255] || &rb2[last_px..last_px + 4] != [0, 0, 255, 255] {
        return Err(format!("L20 frame2 pixel0={:?}", &rb2[0..4]));
    }
    Ok(())
}

fn spv_w9_fullscreen_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let i32_t = b.type_int(32, 1);
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);

    let p_in_i = b.type_pointer(None, StorageClass::Input, i32_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);
    let p_out_v2 = b.type_pointer(None, StorageClass::Output, v2f);
    let v_vid = b.variable(p_in_i, None, StorageClass::Input, None);
    let v_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
    let v_uv = b.variable(p_out_v2, None, StorageClass::Output, None);
    b.decorate(v_vid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    b.decorate(v_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(v_uv, Decoration::Location, [Operand::LiteralBit32(0)]);

    let ci1 = b.constant_bit32(i32_t, 1);
    let ci2 = b.constant_bit32(i32_t, 2);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cf2 = b.constant_bit32(f32_t, 2.0f32.to_bits());
    let cf3 = b.constant_bit32(f32_t, 3.0f32.to_bits());
    let cm1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let vid = b.load(i32_t, None, v_vid, None, []).unwrap();
    let is_1 = b.i_equal(bool_t, None, vid, ci1).unwrap();
    let is_2 = b.i_equal(bool_t, None, vid, ci2).unwrap();
    let px = b.select(f32_t, None, is_1, cf3, cm1).unwrap();
    let py = b.select(f32_t, None, is_2, cf3, cm1).unwrap();
    let ux = b.select(f32_t, None, is_1, cf2, cf0).unwrap();
    let uy = b.select(f32_t, None, is_2, cf2, cf0).unwrap();
    let pos = b.composite_construct(v4f, None, [px, py, cf0, cf1]).unwrap();
    let uv = b.composite_construct(v2f, None, [ux, uy]).unwrap();
    b.store(v_pos, pos, None, []).unwrap();
    b.store(v_uv, uv, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, m, "main", [v_vid, v_pos, v_uv]);
    assemble(b)
}

fn spv_w9_sample_2d_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v2f = b.type_vector(f32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let img_t = b.type_image(f32_t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let samp_img_t = b.type_sampled_image(img_t);
    let p_tex = b.type_pointer(None, StorageClass::UniformConstant, samp_img_t);
    let p_in = b.type_pointer(None, StorageClass::Input, v2f);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);

    let v_tex = b.variable(p_tex, None, StorageClass::UniformConstant, None);
    let v_uv = b.variable(p_in, None, StorageClass::Input, None);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_tex, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_tex, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_uv, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let si = b.load(samp_img_t, None, v_tex, None, []).unwrap();
    let uv = b.load(v2f, None, v_uv, None, []).unwrap();
    let col = b.image_sample_implicit_lod(v4f, None, si, uv, None, []).unwrap();
    b.store(v_out, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_tex, v_uv, v_out]);
    assemble(b)
}

fn spv_w9_solid_fs(rgba: [f32; 4]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(f32_t, rgba[0].to_bits());
    let c1 = b.constant_bit32(f32_t, rgba[1].to_bits());
    let c2 = b.constant_bit32(f32_t, rgba[2].to_bits());
    let c3 = b.constant_bit32(f32_t, rgba[3].to_bits());
    let col = b.constant_composite(v4f, [c0, c1, c2, c3]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_out, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_out]);
    assemble(b)
}

fn spv_w9_multiview_vs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::MultiView);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let i32_t = b.type_int(32, 1);
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);

    let p_in_i = b.type_pointer(None, StorageClass::Input, i32_t);
    let p_in_u = b.type_pointer(None, StorageClass::Input, u32_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let v_vid = b.variable(p_in_i, None, StorageClass::Input, None);
    let v_view = b.variable(p_in_u, None, StorageClass::Input, None);
    let v_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
    let v_col = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(v_vid, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::VertexIndex)]);
    b.decorate(v_view, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::ViewIndex)]);
    b.decorate(v_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(v_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_col, Decoration::Flat, []);

    let ci1 = b.constant_bit32(i32_t, 1);
    let ci2 = b.constant_bit32(i32_t, 2);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cf3 = b.constant_bit32(f32_t, 3.0f32.to_bits());
    let cfq = b.constant_bit32(f32_t, 0.25f32.to_bits());
    let cm1 = b.constant_bit32(f32_t, (-1.0f32).to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let vid = b.load(i32_t, None, v_vid, None, []).unwrap();
    let is_1 = b.i_equal(bool_t, None, vid, ci1).unwrap();
    let is_2 = b.i_equal(bool_t, None, vid, ci2).unwrap();
    let px = b.select(f32_t, None, is_1, cf3, cm1).unwrap();
    let py = b.select(f32_t, None, is_2, cf3, cm1).unwrap();
    let pos = b.composite_construct(v4f, None, [px, py, cf0, cf1]).unwrap();
    b.store(v_pos, pos, None, []).unwrap();

    let vi = b.load(u32_t, None, v_view, None, []).unwrap();
    let vf = b.convert_u_to_f(f32_t, None, vi).unwrap();
    let vr = b.f_mul(f32_t, None, vf, cfq).unwrap();
    let col = b.composite_construct(v4f, None, [vr, cf0, cf0, cf1]).unwrap();
    b.store(v_col, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, m, "main", [v_vid, v_view, v_pos, v_col]);
    assemble(b)
}

fn spv_w9_multiview_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::MultiView);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);

    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_in_u = b.type_pointer(None, StorageClass::Input, u32_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let v_in = b.variable(p_in_v4, None, StorageClass::Input, None);
    let v_view = b.variable(p_in_u, None, StorageClass::Input, None);
    let v_out = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(v_in, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_in, Decoration::Flat, []);
    b.decorate(v_view, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::ViewIndex)]);
    b.decorate(v_view, Decoration::Flat, []);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cfq = b.constant_bit32(f32_t, 0.25f32.to_bits());
    let cfh = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let in_col = b.load(v4f, None, v_in, None, []).unwrap();
    let r = b.composite_extract(f32_t, None, in_col, [0]).unwrap();
    let vi = b.load(u32_t, None, v_view, None, []).unwrap();
    let vf = b.convert_u_to_f(f32_t, None, vi).unwrap();
    let g = b.f_mul(f32_t, None, vf, cfq).unwrap();
    let out = b.composite_construct(v4f, None, [r, g, cfh, cf1]).unwrap();
    b.store(v_out, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_in, v_view, v_out]);
    assemble(b)
}

fn spv_w9_subpass_invert_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.capability(Capability::InputAttachment);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let i32_t = b.type_int(32, 1);
    let f32_t = b.type_float(32, None);
    let v2i = b.type_vector(i32_t, 2);
    let v4f = b.type_vector(f32_t, 4);
    let img_t = b.type_image(f32_t, Dim::DimSubpassData, 0, 0, 0, 2, ImageFormat::Unknown, None);
    let p_img = b.type_pointer(None, StorageClass::UniformConstant, img_t);
    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let v_img = b.variable(p_img, None, StorageClass::UniformConstant, None);
    let v_fc = b.variable(p_in_v4, None, StorageClass::Input, None);
    let v_out = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(v_img, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_img, Decoration::InputAttachmentIndex, [Operand::LiteralBit32(0)]);
    b.decorate(v_fc, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::FragCoord)]);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let ci0 = b.constant_bit32(i32_t, 0);
    let cxy0 = b.constant_composite(v2i, [ci0, ci0]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let _fc = b.load(v4f, None, v_fc, None, []).unwrap();
    let img = b.load(img_t, None, v_img, None, []).unwrap();
    let px = b.image_read(v4f, None, img, cxy0, None, []).unwrap();
    let pr = b.composite_extract(f32_t, None, px, [0]).unwrap();
    let pg = b.composite_extract(f32_t, None, px, [1]).unwrap();
    let pb = b.composite_extract(f32_t, None, px, [2]).unwrap();
    let ir = b.f_sub(f32_t, None, cf1, pr).unwrap();
    let ig = b.f_sub(f32_t, None, cf1, pg).unwrap();
    let ib = b.f_sub(f32_t, None, cf1, pb).unwrap();
    let out = b.composite_construct(v4f, None, [ir, ig, ib, cf1]).unwrap();
    b.store(v_out, out, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_img, v_fc, v_out]);
    assemble(b)
}

fn spv_w9_ev_write_cs(magic: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let arr = b.type_runtime_array(u32_t);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cmagic = b.constant_bit32(u32_t, magic);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(p_u32, None, v_ssbo, [c0, c0]).unwrap();
    b.store(p0, cmagic, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_ssbo]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);
    assemble(b)
}

fn spv_w9_ev_xform_cs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let arr = b.type_runtime_array(u32_t);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p0 = b.access_chain(p_u32, None, v_ssbo, [c0, c0]).unwrap();
    let v0 = b.load(u32_t, None, p0, None, []).unwrap();
    let v1 = b.i_add(u32_t, None, v0, c1).unwrap();
    let p1 = b.access_chain(p_u32, None, v_ssbo, [c0, c1]).unwrap();
    b.store(p1, v1, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_ssbo]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);
    assemble(b)
}

fn spv_w9_ev_read_fs(expected: u32) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let bool_t = b.type_bool();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);

    let arr = b.type_runtime_array(u32_t);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(4)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_u32 = b.type_pointer(None, StorageClass::StorageBuffer, u32_t);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cexp = b.constant_bit32(u32_t, expected);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let green = b.constant_composite(v4f, [cf0, cf1, cf0, cf1]);
    let red = b.constant_composite(v4f, [cf1, cf0, cf0, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p1 = b.access_chain(p_u32, None, v_ssbo, [c0, c1]).unwrap();
    let v1 = b.load(u32_t, None, p1, None, []).unwrap();
    let ok = b.i_equal(bool_t, None, v1, cexp).unwrap();
    let col = b.select(v4f, None, ok, green, red).unwrap();
    b.store(v_out, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_ssbo, v_out]);
    assemble(b)
}

fn spv_w9_ssbo_color_fs() -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let arr = b.type_runtime_array(v4f);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let p_out = b.type_pointer(None, StorageClass::Output, v4f);
    let v_out = b.variable(p_out, None, StorageClass::Output, None);
    b.decorate(v_out, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.access_chain(p_v4f, None, v_ssbo, [c0, c0]).unwrap();
    let col = b.load(v4f, None, p, None, []).unwrap();
    b.store(v_out, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, m, "main", [v_ssbo, v_out]);
    assemble(b)
}

fn spv_w9_prep_color_cs(rgba: [f32; 4]) -> Vec<u8> {
    let mut b = Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let arr = b.type_runtime_array(v4f);
    b.decorate(arr, Decoration::ArrayStride, [Operand::LiteralBit32(16)]);
    let st = b.type_struct([arr]);
    b.decorate(st, Decoration::Block, []);
    b.member_decorate(st, 0, Decoration::Offset, [Operand::LiteralBit32(0)]);
    let p_ssbo = b.type_pointer(None, StorageClass::StorageBuffer, st);
    let p_v4f = b.type_pointer(None, StorageClass::StorageBuffer, v4f);
    let v_ssbo = b.variable(p_ssbo, None, StorageClass::StorageBuffer, None);
    b.decorate(v_ssbo, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_ssbo, Decoration::Binding, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let f0 = b.constant_bit32(f32_t, rgba[0].to_bits());
    let f1 = b.constant_bit32(f32_t, rgba[1].to_bits());
    let f2 = b.constant_bit32(f32_t, rgba[2].to_bits());
    let f3 = b.constant_bit32(f32_t, rgba[3].to_bits());
    let col = b.constant_composite(v4f, [f0, f1, f2, f3]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p = b.access_chain(p_v4f, None, v_ssbo, [c0, c0]).unwrap();
    b.store(p, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, m, "main", [v_ssbo]);
    b.execution_mode(m, ExecutionMode::LocalSize, [1, 1, 1]);
    assemble(b)
}

fn w9_make_dyn_gfx_pipeline(
    ctx: &VkCtx,
    vs_spv: &[u8],
    fs_spv: &[u8],
    layout: vk::PipelineLayout,
    color_fmt: vk::Format,
    blend_alpha: bool,
) -> Result<(vk::ShaderModule, vk::ShaderModule, vk::Pipeline), String> {
    let vs = ctx.create_shader(vs_spv)?;
    let fs = ctx.create_shader(fs_spv)?;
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
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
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
    let mut att = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    if blend_alpha {
        att = att
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ZERO)
            .alpha_blend_op(vk::BlendOp::ADD);
    }
    let atts = [att];
    let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&atts);
    let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
        .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
    let fmts = [color_fmt];
    let mut rend = vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&fmts);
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
        .push_next(&mut rend)];
    let pipe = unsafe {
        ctx.device
            .create_graphics_pipelines(vk::PipelineCache::null(), &pci, None)
    }
    .map_err(|(_, e)| format!("w9 create_graphics_pipelines: {e:?}"))?[0];
    Ok((vs, fs, pipe))
}

fn w9_encode_bc7_mode5_solid(r7: u8, g7: u8, b7: u8, a8: u8) -> [u8; 16] {
    let mut bits: u128 = 0;
    let mut pos = 0u32;
    let mut put = |val: u128, nbits: u32| {
        bits |= (val & ((1u128 << nbits) - 1)) << pos;
        pos += nbits;
    };
    put(0b100000, 6); // Mode 5
    put(0, 2); // rotation
    put(u128::from(r7), 7);
    put(u128::from(r7), 7);
    put(u128::from(g7), 7);
    put(u128::from(g7), 7);
    put(u128::from(b7), 7);
    put(u128::from(b7), 7);
    put(u128::from(a8), 8);
    put(u128::from(a8), 8);
    let _ = pos;
    bits.to_le_bytes()
}

/// L21: BC1 (UNORM/SRGB), BC3 (UNORM), BC4 (UNORM), BC5 (UNORM), BC7 (UNORM)
/// 4x4 block textures uploaded via `vkCmdCopyBufferToImage` + sampled in FS,
/// plus extended formats (`R16G16_SFLOAT`, `R8G8B8A8_SNORM`, `R32G32_SFLOAT`,
/// `B10G11R11_UFLOAT`).
fn run_l21(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.has_bc_formats {
        return Err("CAPS_BC_FORMATS / textureCompressionBC not advertised".to_string());
    }
    let sampler = unsafe {
        ctx.device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::NEAREST)
                .min_filter(vk::Filter::NEAREST)
                .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
            None,
        )
    }
    .map_err(|e| format!("L21 sampler: {e:?}"))?;
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&[vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT)]),
            None,
        )
    }
    .map_err(|e| format!("L21 dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L21 pl: {e:?}"))?;
    let (vs, fs, pipe) = w9_make_dyn_gfx_pipeline(
        ctx,
        &spv_w9_fullscreen_vs(),
        &spv_w9_sample_2d_fs(),
        pl,
        vk::Format::R8G8B8A8_UNORM,
        false,
    )?;
    let (out_img, out_mem, out_view) = ctx.alloc_image_2d(
        4,
        4,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let sample_and_verify = |fmt: vk::Format,
                                 upload_bytes: &[u8],
                                 expected: [u8; 4],
                                 tol: u8,
                                 label: &str|
     -> Result<(), String> {
        let (tex_img, tex_mem, tex_view) = ctx.alloc_image_2d(
            4,
            4,
            1,
            1,
            fmt,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            vk::ImageCreateFlags::empty(),
            vk::ImageViewType::TYPE_2D,
            vk::ImageAspectFlags::COLOR,
        )?;
        let (stg_buf, stg_mem) = ctx.alloc_buffer(
            upload_bytes.len().max(256) as u64,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        ctx.upload_buffer(stg_mem, upload_bytes)?;

        ctx.record_and_submit(|cb| unsafe {
            let reg = [vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D { width: 4, height: 4, depth: 1 })];
            ctx.device.cmd_copy_buffer_to_image(
                cb,
                stg_buf,
                tex_img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &reg,
            );
            let att = [vk::RenderingAttachmentInfo::default()
                .image_view(out_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)];
            ctx.device.cmd_begin_rendering(
                cb,
                &vk::RenderingInfo::default()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: 4, height: 4 },
                    })
                    .layer_count(1)
                    .color_attachments(&att),
            );
            ctx.device
                .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
            ctx.device.cmd_set_viewport(
                cb,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: 4.0,
                    height: 4.0,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            ctx.device.cmd_set_scissor(
                cb,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 4, height: 4 },
                }],
            );
            let ii = [vk::DescriptorImageInfo::default()
                .sampler(sampler)
                .image_view(tex_view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let wds = [vk::WriteDescriptorSet::default()
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii)];
            ctx.push_desc_ext
                .cmd_push_descriptor_set(cb, vk::PipelineBindPoint::GRAPHICS, pl, 0, &wds);
            ctx.device.cmd_draw(cb, 3, 1, 0, 0);
            ctx.device.cmd_end_rendering(cb);
        })?;

        let rb = ctx.copy_img_to_buf(out_img, 4, 4, vk::ImageAspectFlags::COLOR, 64)?;
        unsafe {
            ctx.device.destroy_buffer(stg_buf, None);
            ctx.device.free_memory(stg_mem, None);
            ctx.device.destroy_image_view(tex_view, None);
            ctx.device.destroy_image(tex_img, None);
            ctx.device.free_memory(tex_mem, None);
        }
        let got = [rb[0], rb[1], rb[2], rb[3]];
        for c in 0..4 {
            if got[c].abs_diff(expected[c]) > tol {
                return Err(format!(
                    "L21 {label}: got={got:?} expected={expected:?} (tol={tol})"
                ));
            }
        }
        Ok(())
    };

    // BC1_RGBA_UNORM: c0 = 0xF800 (red), c1 = 0, indices = 0 -> [255, 0, 0, 255]
    let mut bc1_red = [0u8; 8];
    bc1_red[0..2].copy_from_slice(&0xF800u16.to_le_bytes());
    sample_and_verify(
        vk::Format::BC1_RGBA_UNORM_BLOCK,
        &bc1_red,
        [255, 0, 0, 255],
        2,
        "BC1_RGBA_UNORM",
    )?;

    // BC1_RGB_SRGB: c0 = 0x8410 (~0.516, 0.508, 0.516 sRGB -> ~0.22-0.24 linear -> ~58/255)
    let mut bc1_srgb_mid = [0u8; 8];
    bc1_srgb_mid[0..2].copy_from_slice(&0x8410u16.to_le_bytes());
    sample_and_verify(
        vk::Format::BC1_RGB_SRGB_BLOCK,
        &bc1_srgb_mid,
        [58, 57, 58, 255],
        8,
        "BC1_RGB_SRGB",
    )?;

    // BC3_UNORM: alpha0=128, alpha1=0, color0=0x001F (blue) -> [0, 0, 255, 128]
    let mut bc3_blue_half_a = [0u8; 16];
    bc3_blue_half_a[0] = 128;
    bc3_blue_half_a[8..10].copy_from_slice(&0x001Fu16.to_le_bytes());
    sample_and_verify(
        vk::Format::BC3_UNORM_BLOCK,
        &bc3_blue_half_a,
        [0, 0, 255, 128],
        2,
        "BC3_UNORM",
    )?;

    // BC4_UNORM: r0=255, r1=0 -> [255, 0, 0, 255]
    let bc4 = [255u8, 0, 0, 0, 0, 0, 0, 0];
    sample_and_verify(vk::Format::BC4_UNORM_BLOCK, &bc4, [255, 0, 0, 255], 2, "BC4_UNORM")?;

    // BC5_UNORM: r0=255, g0=255 -> [255, 255, 0, 255]
    let mut bc5 = [0u8; 16];
    bc5[0] = 255;
    bc5[8] = 255;
    sample_and_verify(vk::Format::BC5_UNORM_BLOCK, &bc5, [255, 255, 0, 255], 2, "BC5_UNORM")?;

    // BC7_UNORM Mode 5 solid cyan: r7=0, g7=127, b7=127, a8=255 -> [0, 255, 255, 255]
    let bc7 = w9_encode_bc7_mode5_solid(0, 127, 127, 255);
    sample_and_verify(vk::Format::BC7_UNORM_BLOCK, &bc7, [0, 255, 255, 255], 2, "BC7_UNORM")?;

    // Extended formats:
    // R16G16_SFLOAT: (1.0f16=0x3C00, 0.5f16=0x3800) -> [255, 128, 0, 255]
    let mut r16g16 = Vec::with_capacity(16 * 4);
    for _ in 0..16 {
        r16g16.extend_from_slice(&0x3C00u16.to_le_bytes());
        r16g16.extend_from_slice(&0x3800u16.to_le_bytes());
    }
    sample_and_verify(vk::Format::R16G16_SFLOAT, &r16g16, [255, 128, 0, 255], 2, "R16G16_SFLOAT")?;

    // R8G8B8A8_SNORM: (127, -127, 64, 127) -> clamped to [0,1] in RGBA8 UNORM output -> [255, 0, 128, 255]
    let mut rgba8_snorm = Vec::with_capacity(16 * 4);
    for _ in 0..16 {
        rgba8_snorm.extend_from_slice(&[127i8 as u8, (-127i8) as u8, 64i8 as u8, 127i8 as u8]);
    }
    sample_and_verify(
        vk::Format::R8G8B8A8_SNORM,
        &rgba8_snorm,
        [255, 0, 128, 255],
        3,
        "R8G8B8A8_SNORM",
    )?;

    // R32G32_SFLOAT: (0.25, 0.75) -> [64, 191, 0, 255]
    let mut r32g32 = Vec::with_capacity(16 * 8);
    for _ in 0..16 {
        r32g32.extend_from_slice(&0.25f32.to_le_bytes());
        r32g32.extend_from_slice(&0.75f32.to_le_bytes());
    }
    sample_and_verify(vk::Format::R32G32_SFLOAT, &r32g32, [64, 191, 0, 255], 2, "R32G32_SFLOAT")?;

    // B10G11R11_UFLOAT_PACK32: (R=0.5->0x380, G=1.0->0x3C0, B=0.25->0x1A0?)
    // Wait: IEEE 754 binary16 with 5-bit exp: 0.5 -> exp=14<<6=0x380 (11f), 1.0 -> exp=15<<6=0x3C0 (11f),
    // 0.25 -> exp=13<<5=0x1A0 (10f).
    let packed_11_11_10: u32 = 0x380u32 | (0x3C0u32 << 11) | (0x1A0u32 << 22);
    let mut b10g11r11 = Vec::with_capacity(16 * 4);
    for _ in 0..16 {
        b10g11r11.extend_from_slice(&packed_11_11_10.to_le_bytes());
    }
    sample_and_verify(
        vk::Format::B10G11R11_UFLOAT_PACK32,
        &b10g11r11,
        [128, 255, 64, 255],
        3,
        "B10G11R11_UFLOAT",
    )?;

    unsafe {
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_sampler(sampler, None);
        ctx.device.destroy_image_view(out_view, None);
        ctx.device.destroy_image(out_img, None);
        ctx.device.free_memory(out_mem, None);
    }
    Ok(())
}

/// L22: Multiview dynamic rendering (`viewMask = 0b101` onto 3-layer `R8G8B8A8_UNORM` 2D array),
/// VS + FS reading `BuiltIn::ViewIndex`, verifying layer 0, untouched layer 1, and layer 2.
fn run_l22(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.has_multiview_subpass {
        return Err("CAPS_MULTIVIEW_SUBPASS / multiview not advertised".to_string());
    }
    let (arr_img, arr_mem, arr_view) = ctx.alloc_image_2d(
        4,
        4,
        1,
        3,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D_ARRAY,
        vk::ImageAspectFlags::COLOR,
    )?;
    let pl = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L22 pl: {e:?}"))?;
    let (vs, fs, pipe) = w9_make_dyn_gfx_pipeline(
        ctx,
        &spv_w9_multiview_vs(),
        &spv_w9_multiview_fs(),
        pl,
        vk::Format::R8G8B8A8_UNORM,
        false,
    )?;

    ctx.record_and_submit(|cb| unsafe {
        // Pre-clear all 3 layers to distinct sentinel green [0, 128, 0, 255].
        ctx.device.cmd_clear_color_image(
            cb,
            arr_img,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &vk::ClearColorValue { float32: [0.0, 0.5, 0.0, 1.0] },
            &[vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 3,
            }],
        );
        let mb = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::TRANSFER)
            .src_access_mask(vk::AccessFlags2::TRANSFER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags2::COLOR_ATTACHMENT_WRITE)];
        ctx.device
            .cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().memory_barriers(&mb));

        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(arr_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } })];
        ctx.device.cmd_begin_rendering(
            cb,
            &vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 4, height: 4 },
                })
                .layer_count(1)
                .view_mask(0b101)
                .color_attachments(&att),
        );
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe);
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 4, height: 4 },
            }],
        );
        ctx.device.cmd_draw(cb, 3, 1, 0, 0);
        ctx.device.cmd_end_rendering(cb);
    })?;

    let (rb_buf, rb_mem) = ctx.alloc_buffer(64 * 3, vk::BufferUsageFlags::TRANSFER_DST)?;
    ctx.record_and_submit(|cb| unsafe {
        let regs = [0u32, 1, 2].map(|layer| {
            vk::BufferImageCopy::default()
                .buffer_offset(u64::from(layer) * 64)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: layer,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D { width: 4, height: 4, depth: 1 })
        });
        ctx.device.cmd_copy_image_to_buffer(
            cb,
            arr_img,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            rb_buf,
            &regs,
        );
    })?;
    let rb = ctx.read_buffer(rb_mem, 64 * 3)?;

    unsafe {
        ctx.device.destroy_buffer(rb_buf, None);
        ctx.device.free_memory(rb_mem, None);
        ctx.device.destroy_pipeline(pipe, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_shader_module(fs, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_image_view(arr_view, None);
        ctx.device.destroy_image(arr_img, None);
        ctx.device.free_memory(arr_mem, None);
    }

    let l0 = [rb[0], rb[1], rb[2], rb[3]];
    let l1 = [rb[64], rb[65], rb[66], rb[67]];
    let l2 = [rb[128], rb[129], rb[130], rb[131]];
    let close = |a: [u8; 4], b: [u8; 4]| {
        (0..4).all(|c| a[c].abs_diff(b[c]) <= 2)
    };
    if !close(l0, [0, 0, 128, 255]) || !close(l1, [0, 128, 0, 255]) || !close(l2, [128, 128, 128, 255]) {
        return Err(format!("L22 multiview layers mismatch: l0={l0:?} l1={l1:?} l2={l2:?}"));
    }
    Ok(())
}

/// L23: 2-subpass `VkRenderPass2` (`vkCmdBeginRenderPass2` -> subpass 0 draws solid color into att0 ->
/// `vkCmdNextSubpass2` -> subpass 1 reads att0 via `Dim::SubpassData` + writes inverted color to att1).
fn run_l23(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.has_multiview_subpass {
        return Err("CAPS_MULTIVIEW_SUBPASS not advertised".to_string());
    }
    let (img0, mem0, view0) = ctx.alloc_image_2d(
        8,
        8,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::INPUT_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;
    let (img1, mem1, view1) = ctx.alloc_image_2d(
        8,
        8,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let rp_atts = [
        vk::AttachmentDescription2::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE),
        vk::AttachmentDescription2::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE),
    ];
    let sp0_col = [vk::AttachmentReference2::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let sp1_in = [vk::AttachmentReference2::default()
        .attachment(0)
        .layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
        .aspect_mask(vk::ImageAspectFlags::COLOR)];
    let sp1_col = [vk::AttachmentReference2::default()
        .attachment(1)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let rp_subs = [
        vk::SubpassDescription2::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&sp0_col),
        vk::SubpassDescription2::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .input_attachments(&sp1_in)
            .color_attachments(&sp1_col),
    ];
    let rp = unsafe {
        ctx.device.create_render_pass2(
            &vk::RenderPassCreateInfo2::default()
                .attachments(&rp_atts)
                .subpasses(&rp_subs),
            None,
        )
    }
    .map_err(|e| format!("L23 create_render_pass2: {e:?}"))?;
    let fb_views = [view0, view1];
    let fb = unsafe {
        ctx.device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(rp)
                .attachments(&fb_views)
                .width(8)
                .height(8)
                .layers(1),
            None,
        )
    }
    .map_err(|e| format!("L23 create_framebuffer: {e:?}"))?;

    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .bindings(&[vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT)]),
            None,
        )
    }
    .map_err(|e| format!("L23 dsl: {e:?}"))?;
    let pl0 = unsafe {
        ctx.device
            .create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
    }
    .map_err(|e| format!("L23 pl0: {e:?}"))?;
    let pl1 = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L23 pl1: {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::INPUT_ATTACHMENT)
                    .descriptor_count(1)]),
            None,
        )
    }
    .map_err(|e| format!("L23 dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("L23 alloc ds: {e:?}"))?[0];
    let ii = [vk::DescriptorImageInfo::default()
        .image_view(view0)
        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                .image_info(&ii)],
            &[],
        );
    }

    let make_rp_pipe = |fs_spv: &[u8], layout: vk::PipelineLayout, subpass: u32| -> Result<(vk::ShaderModule, vk::ShaderModule, vk::Pipeline), String> {
        let vs = ctx.create_shader(&spv_w9_fullscreen_vs())?;
        let fs = ctx.create_shader(fs_spv)?;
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
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let ds_st = vk::PipelineDepthStencilStateCreateInfo::default();
        let ba = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&ba);
        let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
            .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
        let p = unsafe {
            ctx.device.create_graphics_pipelines(
                vk::PipelineCache::null(),
                &[vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vi)
                    .input_assembly_state(&ia)
                    .viewport_state(&vp)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .depth_stencil_state(&ds_st)
                    .color_blend_state(&cb_st)
                    .dynamic_state(&dyn_st)
                    .layout(layout)
                    .render_pass(rp)
                    .subpass(subpass)],
                None,
            )
        }
        .map_err(|(_, e)| format!("L23 create_graphics_pipelines({subpass}): {e:?}"))?[0];
        Ok((vs, fs, p))
    };

    let (vs0, fs0, pipe0) = make_rp_pipe(&spv_w9_solid_fs([0.25, 0.5, 0.75, 1.0]), pl0, 0)?;
    let (vs1, fs1, pipe1) = make_rp_pipe(&spv_w9_subpass_invert_fs(), pl1, 1)?;

    ctx.record_and_submit(|cb| unsafe {
        let clears = [
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } },
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } },
        ];
        ctx.device.cmd_begin_render_pass2(
            cb,
            &vk::RenderPassBeginInfo::default()
                .render_pass(rp)
                .framebuffer(fb)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 8, height: 8 },
                })
                .clear_values(&clears),
            &vk::SubpassBeginInfo::default().contents(vk::SubpassContents::INLINE),
        );
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: 8.0,
                height: 8.0,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 8, height: 8 },
            }],
        );
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe0);
        ctx.device.cmd_draw(cb, 3, 1, 0, 0);

        ctx.device.cmd_next_subpass2(
            cb,
            &vk::SubpassBeginInfo::default().contents(vk::SubpassContents::INLINE),
            &vk::SubpassEndInfo::default(),
        );
        ctx.device
            .cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, pipe1);
        ctx.device
            .cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, pl1, 0, &[ds], &[]);
        ctx.device.cmd_draw(cb, 3, 1, 0, 0);
        ctx.device
            .cmd_end_render_pass2(cb, &vk::SubpassEndInfo::default());
    })?;

    let rb1 = ctx.copy_img_to_buf(img1, 8, 8, vk::ImageAspectFlags::COLOR, 256)?;
    unsafe {
        ctx.device.destroy_pipeline(pipe0, None);
        ctx.device.destroy_shader_module(vs0, None);
        ctx.device.destroy_shader_module(fs0, None);
        ctx.device.destroy_pipeline(pipe1, None);
        ctx.device.destroy_shader_module(vs1, None);
        ctx.device.destroy_shader_module(fs1, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl0, None);
        ctx.device.destroy_pipeline_layout(pl1, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_framebuffer(fb, None);
        ctx.device.destroy_render_pass(rp, None);
        ctx.device.destroy_image_view(view0, None);
        ctx.device.destroy_image(img0, None);
        ctx.device.free_memory(mem0, None);
        ctx.device.destroy_image_view(view1, None);
        ctx.device.destroy_image(img1, None);
        ctx.device.free_memory(mem1, None);
    }

    let got = [rb1[0], rb1[1], rb1[2], rb1[3]];
    let exp = [191u8, 128, 64, 255];
    if (0..4).any(|c| got[c].abs_diff(exp[c]) > 3) {
        return Err(format!("L23 subpass1 inverted mismatch: got={got:?} expected={exp:?}"));
    }
    Ok(())
}

/// L24: GPU `VkEvent` (`vkCmdSetEvent2` -> `vkCmdWaitEvents2` compute->compute + compute->graphics +
/// `vkGetEventStatus == true` -> `vkCmdResetEvent2` -> `vkGetEventStatus == false`) +
/// Phase-1 feature/extension audit (`amd:4609`, all Wave 9B caps, rejecting unsupported features).
fn run_l24(ctx: &VkCtx) -> Result<(), String> {
    // 1. Phase-1 identity / feature / extension audit (`amd:4609`, caps `0x3fff0ee`).
    let mut driver_props = vk::PhysicalDeviceDriverProperties::default();
    let mut mv_props = vk::PhysicalDeviceMultiviewProperties::default();
    let mut p2 = vk::PhysicalDeviceProperties2::default()
        .push_next(&mut driver_props)
        .push_next(&mut mv_props);
    unsafe { ctx.instance.get_physical_device_properties2(ctx.phys, &mut p2) };
    let vendor_id = p2.properties.vendor_id;
    let device_id = p2.properties.device_id;
    let max_mv_count = mv_props.max_multiview_view_count;
    let max_mv_inst = mv_props.max_multiview_instance_index;
    let info_str = unsafe { CStr::from_ptr(driver_props.driver_info.as_ptr()) }
        .to_str()
        .unwrap_or("");
    // `atrium-vk-icd` reports `BackendVendor::Amd as u32 == 1` as vendorID.
    if vendor_id != 1
        || device_id != 4609
        || !info_str.contains("amd:4609")
    {
        return Err(format!(
            "L24 unexpected identity: vendor={vendor_id:#x} device={device_id} driver_info={info_str:?}",
        ));
    }
    if max_mv_count != 6 || max_mv_inst != i32::MAX as u32 {
        return Err(format!(
            "L24 multiview properties mismatch: count={max_mv_count} max_inst={max_mv_inst}",
        ));
    }
    let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
    let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut f2 = vk::PhysicalDeviceFeatures2::default()
        .push_next(&mut v11)
        .push_next(&mut v12)
        .push_next(&mut v13);
    unsafe { ctx.instance.get_physical_device_features2(ctx.phys, &mut f2) };
    if f2.features.texture_compression_bc != vk::TRUE
        || f2.features.logic_op != vk::TRUE
        || v11.multiview != vk::TRUE
        || v12.timeline_semaphore != vk::TRUE
        || v13.dynamic_rendering != vk::TRUE
        || v13.synchronization2 != vk::TRUE
    {
        return Err("L24 missing expected Wave 9B / 0x3fff0ee features".to_string());
    }
    let q_prio = [1.0f32];
    let q_info = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(0)
        .queue_priorities(&q_prio)];
    for (bad_feats, label) in [
        (vk::PhysicalDeviceFeatures::default().geometry_shader(true), "geometryShader"),
        (vk::PhysicalDeviceFeatures::default().tessellation_shader(true), "tessellationShader"),
    ] {
        let res = unsafe {
            ctx.instance.create_device(
                ctx.phys,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&q_info)
                    .enabled_features(&bad_feats),
                None,
            )
        };
        match res {
            Ok(d) => {
                unsafe { d.destroy_device(None) };
                return Err(format!("L24 expected ERROR_FEATURE_NOT_PRESENT for {label}"));
            }
            Err(vk::Result::ERROR_FEATURE_NOT_PRESENT) => {}
            Err(e) => {
                return Err(format!("L24 unexpected error for {label}: {e:?}"));
            }
        }
    }

    // 2. GPU VkEvent compute -> compute -> graphics sync.
    const MAGIC: u32 = 0x1234_5678;
    let (ssbo, ssbo_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    ctx.upload_buffer(ssbo_mem, &[0u8; 16])?;
    let (out_img, out_mem, out_view) = ctx.alloc_image_2d(
        4,
        4,
        1,
        1,
        vk::Format::R8G8B8A8_UNORM,
        vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC,
        vk::ImageCreateFlags::empty(),
        vk::ImageViewType::TYPE_2D,
        vk::ImageAspectFlags::COLOR,
    )?;

    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L24 dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L24 pl: {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)]),
            None,
        )
    }
    .map_err(|e| format!("L24 dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("L24 alloc ds: {e:?}"))?[0];
    let dbi = [vk::DescriptorBufferInfo::default().buffer(ssbo).offset(0).range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&dbi)],
            &[],
        );
    }

    let cs1_mod = ctx.create_shader(&spv_w9_ev_write_cs(MAGIC))?;
    let cs2_mod = ctx.create_shader(&spv_w9_ev_xform_cs())?;
    let cpipes = unsafe {
        ctx.device.create_compute_pipelines(
            vk::PipelineCache::null(),
            &[
                vk::ComputePipelineCreateInfo::default()
                    .stage(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::COMPUTE)
                            .module(cs1_mod)
                            .name(c"main"),
                    )
                    .layout(pl),
                vk::ComputePipelineCreateInfo::default()
                    .stage(
                        vk::PipelineShaderStageCreateInfo::default()
                            .stage(vk::ShaderStageFlags::COMPUTE)
                            .module(cs2_mod)
                            .name(c"main"),
                    )
                    .layout(pl),
            ],
            None,
        )
    }
    .map_err(|(_, e)| format!("L24 compute pipelines: {e:?}"))?;
    let (vs, fs, gpipe) = w9_make_dyn_gfx_pipeline(
        ctx,
        &spv_w9_fullscreen_vs(),
        &spv_w9_ev_read_fs(MAGIC + 1),
        pl,
        vk::Format::R8G8B8A8_UNORM,
        false,
    )?;

    let ev1 = unsafe { ctx.device.create_event(&vk::EventCreateInfo::default(), None) }
        .map_err(|e| format!("L24 create_event(1): {e:?}"))?;
    let ev2 = unsafe { ctx.device.create_event(&vk::EventCreateInfo::default(), None) }
        .map_err(|e| format!("L24 create_event(2): {e:?}"))?;

    ctx.record_and_submit(|cb| unsafe {
        let mb_cc = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)];
        let dep_cc = vk::DependencyInfo::default().memory_barriers(&mb_cc);
        let mb_cg = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_READ)];
        let dep_cg = vk::DependencyInfo::default().memory_barriers(&mb_cg);

        ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipes[0]);
        ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
        ctx.device.cmd_set_event2(cb, ev1, &dep_cc);
        ctx.device.cmd_wait_events2(cb, &[ev1], std::slice::from_ref(&dep_cc));

        ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipes[1]);
        ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
        ctx.device.cmd_dispatch(cb, 1, 1, 1);
        ctx.device.cmd_set_event2(cb, ev2, &dep_cg);
        ctx.device.cmd_wait_events2(cb, &[ev2], std::slice::from_ref(&dep_cg));

        let att = [vk::RenderingAttachmentInfo::default()
            .image_view(out_view)
            .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)];
        ctx.device.cmd_begin_rendering(
            cb,
            &vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 4, height: 4 },
                })
                .layer_count(1)
                .color_attachments(&att),
        );
        ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe);
        ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, pl, 0, &[ds], &[]);
        ctx.device.cmd_set_viewport(
            cb,
            0,
            &[vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: 4.0,
                height: 4.0,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        ctx.device.cmd_set_scissor(
            cb,
            0,
            &[vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 4, height: 4 },
            }],
        );
        ctx.device.cmd_draw(cb, 3, 1, 0, 0);
        ctx.device.cmd_end_rendering(cb);
    })?;

    let ev1_set = unsafe { ctx.device.get_event_status(ev1) }
        .map_err(|e| format!("L24 get_event_status(ev1): {e:?}"))?;
    let ev2_set = unsafe { ctx.device.get_event_status(ev2) }
        .map_err(|e| format!("L24 get_event_status(ev2): {e:?}"))?;
    if !ev1_set || !ev2_set {
        return Err(format!("L24 expected events set: ev1={ev1_set} ev2={ev2_set}"));
    }

    ctx.record_and_submit(|cb| unsafe {
        ctx.device.cmd_reset_event2(cb, ev1, vk::PipelineStageFlags2::ALL_COMMANDS);
        ctx.device.cmd_reset_event2(cb, ev2, vk::PipelineStageFlags2::ALL_COMMANDS);
    })?;
    let ev1_reset = unsafe { ctx.device.get_event_status(ev1) }
        .map_err(|e| format!("L24 get_event_status(ev1 reset): {e:?}"))?;
    if ev1_reset {
        return Err("L24 expected ev1 reset after vkCmdResetEvent2".to_string());
    }

    let img_rb = ctx.copy_img_to_buf(out_img, 4, 4, vk::ImageAspectFlags::COLOR, 64)?;
    let ssbo_rb = ctx.read_buffer(ssbo_mem, 8)?;
    let w0 = u32::from_le_bytes([ssbo_rb[0], ssbo_rb[1], ssbo_rb[2], ssbo_rb[3]]);
    let w1 = u32::from_le_bytes([ssbo_rb[4], ssbo_rb[5], ssbo_rb[6], ssbo_rb[7]]);

    unsafe {
        ctx.device.destroy_event(ev1, None);
        ctx.device.destroy_event(ev2, None);
        ctx.device.destroy_pipeline(gpipe, None);
        ctx.device.destroy_shader_module(vs, None);
        ctx.device.destroy_shader_module(fs, None);
        for p in cpipes {
            ctx.device.destroy_pipeline(p, None);
        }
        ctx.device.destroy_shader_module(cs1_mod, None);
        ctx.device.destroy_shader_module(cs2_mod, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_image_view(out_view, None);
        ctx.device.destroy_image(out_img, None);
        ctx.device.free_memory(out_mem, None);
        ctx.device.destroy_buffer(ssbo, None);
        ctx.device.free_memory(ssbo_mem, None);
    }

    if w0 != MAGIC || w1 != MAGIC + 1 || &img_rb[0..4] != [0, 255, 0, 255] {
        return Err(format!(
            "L24 event sync failed: w0={w0:#x} w1={w1:#x} px0={:?}",
            &img_rb[0..4]
        ));
    }
    Ok(())
}

/// L25: Fresco-style desktop WSI scene via `VK_KHR_swapchain` + `vkCreateAtriumSurfaceEXT`
/// (compute prep -> `VkRenderPass` solid rect + alpha-blended quad -> semaphore/fence acquire+present ->
/// `oldSwapchain` resize 64x64 -> 128x128 -> destroy old -> render & present -> verify).
fn run_l25(ctx: &VkCtx) -> Result<(), String> {
    if !ctx.has_swapchain {
        return Err("VK_KHR_swapchain not advertised on device".to_string());
    }
    type FnCreateAtriumSurface = unsafe extern "C" fn(
        vk::Instance,
        *const std::ffi::c_void,
        *const std::ffi::c_void,
        *mut vk::SurfaceKHR,
    ) -> vk::Result;
    let create_surf_ptr = unsafe {
        ctx._entry
            .get_instance_proc_addr(ctx.instance.handle(), c"vkCreateAtriumSurfaceEXT".as_ptr())
    }
    .ok_or("missing vkCreateAtriumSurfaceEXT")?;
    let create_surf: FnCreateAtriumSurface = unsafe { std::mem::transmute(create_surf_ptr) };
    let mut surface = vk::SurfaceKHR::null();
    let surf_ci: [u32; 6] = [1000230000, 0, 0, 0, 0, 77];
    let sr = unsafe {
        create_surf(
            ctx.instance.handle(),
            surf_ci.as_ptr().cast(),
            std::ptr::null(),
            &mut surface,
        )
    };
    if sr != vk::Result::SUCCESS {
        return Err(format!("L25 vkCreateAtriumSurfaceEXT: {sr:?}"));
    }

    let surf_ext = khr_surface::Instance::new(&ctx._entry, &ctx.instance);
    let sc_ext = khr_swapchain::Device::new(&ctx.instance, &ctx.device);

    let (ssbo, ssbo_mem) = ctx.alloc_buffer(64, vk::BufferUsageFlags::STORAGE_BUFFER)?;
    let dsl = unsafe {
        ctx.device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE | vk::ShaderStageFlags::FRAGMENT),
            ]),
            None,
        )
    }
    .map_err(|e| format!("L25 dsl: {e:?}"))?;
    let pl = unsafe {
        ctx.device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .map_err(|e| format!("L25 pl: {e:?}"))?;
    let dp = unsafe {
        ctx.device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&[vk::DescriptorPoolSize::default()
                    .ty(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)]),
            None,
        )
    }
    .map_err(|e| format!("L25 dp: {e:?}"))?;
    let ds = unsafe {
        ctx.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(dp)
                .set_layouts(&[dsl]),
        )
    }
    .map_err(|e| format!("L25 ds: {e:?}"))?[0];
    let dbi = [vk::DescriptorBufferInfo::default().buffer(ssbo).offset(0).range(64)];
    unsafe {
        ctx.device.update_descriptor_sets(
            &[vk::WriteDescriptorSet::default()
                .dst_set(ds)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&dbi)],
            &[],
        );
    }

    let rp_att = [vk::AttachmentDescription::default()
        .format(vk::Format::R8G8B8A8_UNORM)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)];
    let rp_col = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let rp_sub = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&rp_col)];
    let rp = unsafe {
        ctx.device.create_render_pass(
            &vk::RenderPassCreateInfo::default()
                .attachments(&rp_att)
                .subpasses(&rp_sub),
            None,
        )
    }
    .map_err(|e| format!("L25 rp: {e:?}"))?;

    let cs_mod = ctx.create_shader(&spv_w9_prep_color_cs([0.0, 0.5, 1.0, 1.0]))?;
    let cpipe = unsafe {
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
    .map_err(|(_, e)| format!("L25 cpipe: {e:?}"))?[0];

    let vs_mod = ctx.create_shader(&spv_w9_fullscreen_vs())?;
    let fs_opaque_mod = ctx.create_shader(&spv_w9_ssbo_color_fs())?;
    let fs_overlay_mod = ctx.create_shader(&spv_w9_solid_fs([1.0, 0.0, 0.0, 0.5]))?;
    let build_rp_pipe = |fs_m: vk::ShaderModule, blend: bool| -> Result<vk::Pipeline, String> {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs_mod)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs_m)
                .name(c"main"),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let ds_st = vk::PipelineDepthStencilStateCreateInfo::default();
        let mut att = vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        if blend {
            att = att
                .blend_enable(true)
                .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
                .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .color_blend_op(vk::BlendOp::ADD)
                .src_alpha_blend_factor(vk::BlendFactor::ONE)
                .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
                .alpha_blend_op(vk::BlendOp::ADD);
        }
        let atts = [att];
        let cb_st = vk::PipelineColorBlendStateCreateInfo::default().attachments(&atts);
        let dyn_st = vk::PipelineDynamicStateCreateInfo::default()
            .dynamic_states(&[vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR]);
        let p = unsafe {
            ctx.device.create_graphics_pipelines(
                vk::PipelineCache::null(),
                &[vk::GraphicsPipelineCreateInfo::default()
                    .stages(&stages)
                    .vertex_input_state(&vi)
                    .input_assembly_state(&ia)
                    .viewport_state(&vp)
                    .rasterization_state(&rs)
                    .multisample_state(&ms)
                    .depth_stencil_state(&ds_st)
                    .color_blend_state(&cb_st)
                    .dynamic_state(&dyn_st)
                    .layout(pl)
                    .render_pass(rp)
                    .subpass(0)],
                None,
            )
        }
        .map_err(|(_, e)| format!("L25 gpipe: {e:?}"))?[0];
        Ok(p)
    };
    let gpipe_opaque = build_rp_pipe(fs_opaque_mod, false)?;
    let gpipe_overlay = build_rp_pipe(fs_overlay_mod, true)?;

    let sc1 = unsafe {
        sc_ext.create_swapchain(
            &vk::SwapchainCreateInfoKHR::default()
                .surface(surface)
                .min_image_count(2)
                .image_format(vk::Format::R8G8B8A8_UNORM)
                .image_extent(vk::Extent2D { width: 64, height: 64 })
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC),
            None,
        )
    }
    .map_err(|e| format!("L25 create_swapchain(64): {e:?}"))?;
    let imgs1 = unsafe { sc_ext.get_swapchain_images(sc1) }
        .map_err(|e| format!("L25 get_swapchain_images(1): {e:?}"))?;
    let acq_sem = unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
        .map_err(|e| format!("L25 acq_sem: {e:?}"))?;
    let ren_sem = unsafe { ctx.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
        .map_err(|e| format!("L25 ren_sem: {e:?}"))?;
    let fence = unsafe { ctx.device.create_fence(&vk::FenceCreateInfo::default(), None) }
        .map_err(|e| format!("L25 fence: {e:?}"))?;

    let draw_and_present = |sc: vk::SwapchainKHR, imgs: &[vk::Image], w: u32, h: u32| -> Result<Vec<u8>, String> {
        unsafe { ctx.device.reset_fences(&[fence]) }
            .map_err(|e| format!("L25 reset_fences: {e:?}"))?;
        let (idx, _) = unsafe { sc_ext.acquire_next_image(sc, u64::MAX, acq_sem, vk::Fence::null()) }
            .map_err(|e| format!("L25 acquire_next_image: {e:?}"))?;
        let img = imgs[idx as usize];
        let view = unsafe {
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
        .map_err(|e| format!("L25 view: {e:?}"))?;
        let fb = unsafe {
            ctx.device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(rp)
                    .attachments(&[view])
                    .width(w)
                    .height(h)
                    .layers(1),
                None,
            )
        }
        .map_err(|e| format!("L25 fb: {e:?}"))?;
        let cb = unsafe {
            ctx.device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(ctx.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|e| format!("L25 alloc cb: {e:?}"))?[0];
        unsafe {
            ctx.device.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
        }
        .map_err(|e| format!("L25 begin cb: {e:?}"))?;

        unsafe {
            ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, cpipe);
            ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
            ctx.device.cmd_dispatch(cb, 1, 1, 1);
            let mb = [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .src_access_mask(vk::AccessFlags2::SHADER_WRITE)
                .dst_stage_mask(vk::PipelineStageFlags2::FRAGMENT_SHADER)
                .dst_access_mask(vk::AccessFlags2::SHADER_READ)];
            ctx.device
                .cmd_pipeline_barrier2(cb, &vk::DependencyInfo::default().memory_barriers(&mb));

            let clear = [vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } }];
            ctx.device.cmd_begin_render_pass(
                cb,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(rp)
                    .framebuffer(fb)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: w, height: h },
                    })
                    .clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            ctx.device.cmd_set_viewport(
                cb,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: w as f32,
                    height: h as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            ctx.device.cmd_set_scissor(
                cb,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: w, height: h },
                }],
            );
            ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe_opaque);
            ctx.device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, pl, 0, &[ds], &[]);
            ctx.device.cmd_draw(cb, 3, 1, 0, 0);

            // Overlay alpha-blended rect covering right half.
            ctx.device.cmd_set_scissor(
                cb,
                0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: (w / 2) as i32, y: 0 },
                    extent: vk::Extent2D { width: w / 2, height: h },
                }],
            );
            ctx.device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gpipe_overlay);
            ctx.device.cmd_draw(cb, 3, 1, 0, 0);

            ctx.device.cmd_end_render_pass(cb);
            ctx.device.end_command_buffer(cb)
        }
        .map_err(|e| format!("L25 end cb: {e:?}"))?;

        let wait_sems = [acq_sem];
        let sig_sems = [ren_sem];
        let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let cbs = [cb];
        unsafe {
            ctx.device.queue_submit(
                ctx.queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&wait_sems)
                    .wait_dst_stage_mask(&stages)
                    .command_buffers(&cbs)
                    .signal_semaphores(&sig_sems)],
                fence,
            )
        }
        .map_err(|e| format!("L25 queue_submit: {e:?}"))?;
        unsafe { ctx.device.wait_for_fences(&[fence], true, u64::MAX) }
            .map_err(|e| format!("L25 wait_for_fences: {e:?}"))?;
        unsafe {
            sc_ext.queue_present(
                ctx.queue,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&sig_sems)
                    .swapchains(&[sc])
                    .image_indices(&[idx]),
            )
        }
        .map_err(|e| format!("L25 queue_present: {e:?}"))?;

        let rb = ctx.copy_img_to_buf(img, w, h, vk::ImageAspectFlags::COLOR, u64::from(w) * u64::from(h) * 4)?;
        unsafe {
            ctx.device.free_command_buffers(ctx.cmd_pool, &cbs);
            ctx.device.destroy_framebuffer(fb, None);
            ctx.device.destroy_image_view(view, None);
        }
        Ok(rb)
    };

    let rb1 = draw_and_present(sc1, &imgs1, 64, 64)?;
    let sc2 = unsafe {
        sc_ext.create_swapchain(
            &vk::SwapchainCreateInfoKHR::default()
                .surface(surface)
                .min_image_count(2)
                .image_format(vk::Format::R8G8B8A8_UNORM)
                .image_extent(vk::Extent2D { width: 128, height: 128 })
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
                .old_swapchain(sc1),
            None,
        )
    }
    .map_err(|e| format!("L25 create_swapchain(128): {e:?}"))?;
    unsafe { sc_ext.destroy_swapchain(sc1, None) };
    let imgs2 = unsafe { sc_ext.get_swapchain_images(sc2) }
        .map_err(|e| format!("L25 get_swapchain_images(2): {e:?}"))?;
    let rb2 = draw_and_present(sc2, &imgs2, 128, 128)?;

    unsafe {
        sc_ext.destroy_swapchain(sc2, None);
        ctx.device.destroy_fence(fence, None);
        ctx.device.destroy_semaphore(acq_sem, None);
        ctx.device.destroy_semaphore(ren_sem, None);
        surf_ext.destroy_surface(surface, None);
        ctx.device.destroy_pipeline(gpipe_opaque, None);
        ctx.device.destroy_pipeline(gpipe_overlay, None);
        ctx.device.destroy_shader_module(vs_mod, None);
        ctx.device.destroy_shader_module(fs_opaque_mod, None);
        ctx.device.destroy_shader_module(fs_overlay_mod, None);
        ctx.device.destroy_pipeline(cpipe, None);
        ctx.device.destroy_shader_module(cs_mod, None);
        ctx.device.destroy_render_pass(rp, None);
        ctx.device.destroy_descriptor_pool(dp, None);
        ctx.device.destroy_pipeline_layout(pl, None);
        ctx.device.destroy_descriptor_set_layout(dsl, None);
        ctx.device.destroy_buffer(ssbo, None);
        ctx.device.free_memory(ssbo_mem, None);
    }

    // Left side: [0, 128, 255, 255]; Right side (blended [1,0,0,0.5] over [0,0.5,1,1]): [128, 64, 128, 255]
    let close = |a: [u8; 4], b: [u8; 4]| (0..4).all(|c| a[c].abs_diff(b[c]) <= 3);
    let r1_left = [rb1[0], rb1[1], rb1[2], rb1[3]];
    let r1_right = {
        let off = 48 * 4;
        [rb1[off], rb1[off + 1], rb1[off + 2], rb1[off + 3]]
    };
    let r2_left = [rb2[0], rb2[1], rb2[2], rb2[3]];
    let r2_right = {
        let off = (64 * 128 + 96) * 4;
        [rb2[off], rb2[off + 1], rb2[off + 2], rb2[off + 3]]
    };
    if !close(r1_left, [0, 128, 255, 255])
        || !close(r1_right, [128, 64, 128, 255])
        || !close(r2_left, [0, 128, 255, 255])
        || !close(r2_right, [128, 64, 128, 255])
    {
        return Err(format!(
            "L25 WSI scene mismatch: r1=({r1_left:?}, {r1_right:?}) r2=({r2_left:?}, {r2_right:?})"
        ));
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
    let suites: [(&str, fn(&VkCtx) -> Result<(), String>); 25] = [
        ("L1", run_l1),
        ("L2", run_l2),
        ("L3", run_l3),
        ("L4", run_l4),
        ("L5", run_l5),
        ("L6", run_l6),
        ("L7", run_l7),
        ("L8", run_l8),
        ("L9", run_l9),
        ("L10", run_l10),
        ("L11", run_l11),
        ("L12", run_l12),
        ("L13", run_l13),
        ("L14", run_l14),
        ("L15", run_l15),
        ("L16", run_l16),
        ("L17", run_l17),
        ("L18", run_l18),
        ("L19", run_l19),
        ("L20", run_l20),
        ("L21", run_l21),
        ("L22", run_l22),
        ("L23", run_l23),
        ("L24", run_l24),
        ("L25", run_l25),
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
