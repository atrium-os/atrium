//! Phase 2 end-to-end residency, cache reuse, invalidation, and negative tests.
//!
//! Exercises persistent cross-submit resource residency and pipeline reuse
//! across consecutive `vkQueueSubmit` calls against real `Tier2Backend` +
//! `Tier2Registry`:
//!   1. Immutable persistently mapped buffer reuse across repeated submits
//!      (`buffer_uploads_skipped` rises while rendered output stays identical),
//!      duplicate shader-module cache hits, and refcounted live daemon pipeline
//!      reuse across create/destroy aliasing.
//!   2. Explicit mapped buffer update + `vkFlushMappedMemoryRanges` invalidation
//!      (plus `vkInvalidateMappedMemoryRanges` and range-limit validation).
//!   3. `VkPipelineCache` serialization (`vkGetPipelineCacheData`), `VK_INCOMPLETE`
//!      size handling, corrupt/mismatched blob safe rejection, `vkMergePipelineCaches`
//!      across independent `VkDevice` contexts, and `VkSpecializationInfo`
//!      pipeline key differentiation on the same SPIR-V module.
//!   4. `vkCmdPushConstants` partial offset patching + per-submit deduplication
//!      (`push_constant_reuses`) combined with `vkCmdBeginRendering` `loadOp=LOAD`
//!      preserving prior-submit attachment pixels across submits.
//!   5. Negative destruction-safety and bounded-input tests (`VK_ERROR_DEVICE_LOST`
//!      on re-submit after `vkDestroyBuffer` / `vkFreeMemory` / `vkDestroyImage` /
//!      `vkDestroyPipeline`, oversized push-constants / spec-entries / submit counts,
//!      and independent multi-device teardown/recreation).

mod common;

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct_gpu_host::{Backend, Listener, Tier2Backend, Tier2Registry};
use atrium_spv_loader::LoaderConfig;
use atrium_vk_icd::{
    device_residency_stats, vkAllocateCommandBuffers, vkAllocateMemory, vkBeginCommandBuffer,
    vkBindBufferMemory, vkBindImageMemory, vkCmdBeginRenderPass, vkCmdBeginRendering,
    vkCmdBindPipeline, vkCmdBindVertexBuffers, vkCmdDispatch, vkCmdDraw, vkCmdEndRenderPass,
    vkCmdEndRendering, vkCmdPushConstants, vkCmdSetScissor, vkCmdSetViewport,
    vkCreateBuffer, vkCreateCommandPool, vkCreateComputePipelines, vkCreateDevice,
    vkCreateFramebuffer, vkCreateGraphicsPipelines, vkCreateImage, vkCreateImageView,
    vkCreateInstance, vkCreatePipelineCache, vkCreatePipelineLayout, vkCreateRenderPass,
    vkDestroyBuffer, vkDestroyDevice, vkDestroyImage, vkDestroyInstance, vkDestroyPipeline,
    vkDestroyPipelineCache, vkDeviceWaitIdle, vkEndCommandBuffer, vkEnumeratePhysicalDevices,
    vkFlushMappedMemoryRanges, vkFreeMemory, vkGetDeviceQueue, vkGetImageMemoryRequirements,
    vkGetPipelineCacheData, vkInvalidateMappedMemoryRanges, vkMapMemory, vkMergePipelineCaches,
    vkQueueSubmit, vkQueueWaitIdle,
};
use tempfile::TempDir;

use common::{
    EnvLock, VkCommandBuffer, VkDevice, VkInstance, VkPhysicalDevice, VkQueue,
    build_constant_color_fs, build_passthrough_vs, locate_compile_binary, make_shader_module,
    tmp_socket,
};

struct TestDaemon {
    sock: std::path::PathBuf,
    _cache_dir: TempDir,
    tier2_backend: Arc<Tier2Backend>,
    _server_thread: thread::JoinHandle<()>,
    _env: EnvLock,
}

impl TestDaemon {
    fn start(name: &str) -> Self {
        let sock = tmp_socket(name);
        let _ = std::fs::remove_file(&sock);
        let cache_dir = TempDir::new().unwrap();
        let registry = Arc::new(Tier2Registry::new(LoaderConfig {
            cache_root: cache_dir.path().to_path_buf(),
            abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
            compile_binary: locate_compile_binary(),
        }));
        let tier2_backend = Arc::new(Tier2Backend::new(registry.clone()));
        let backend_for_listener: Arc<dyn Backend> = tier2_backend.clone();
        let listener = Listener::bind(&sock, backend_for_listener)
            .unwrap()
            .with_tier2_registry(registry);
        let server_thread = thread::spawn(move || {
            let _ = listener.accept_loop();
        });
        thread::sleep(Duration::from_millis(50));
        let env = EnvLock::set(&sock);
        Self {
            sock,
            _cache_dir: cache_dir,
            tier2_backend,
            _server_thread: server_thread,
            _env: env,
        }
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.sock);
    }
}

fn create_instance_and_pd() -> (VkInstance, VkPhysicalDevice) {
    let mut instance: VkInstance = std::ptr::null_mut();
    unsafe {
        assert_eq!(vkCreateInstance(std::ptr::null(), std::ptr::null(), &mut instance), 0);
    }
    let mut pds: [VkPhysicalDevice; 1] = [std::ptr::null_mut(); 1];
    let mut cap: u32 = 1;
    unsafe {
        assert_eq!(vkEnumeratePhysicalDevices(instance, &mut cap, pds.as_mut_ptr()), 0);
    }
    assert_eq!(cap, 1);
    (instance, pds[0])
}

fn create_device_and_queue(pd: VkPhysicalDevice) -> (VkDevice, VkQueue) {
    let mut device: VkDevice = std::ptr::null_mut();
    unsafe {
        assert_eq!(vkCreateDevice(pd, std::ptr::null(), std::ptr::null(), &mut device), 0);
    }
    let mut queue: VkQueue = std::ptr::null_mut();
    unsafe { vkGetDeviceQueue(device, 0, 0, &mut queue); }
    (device, queue)
}

fn create_mapped_vertex_buffer(device: VkDevice, initial_verts: [[f32; 3]; 3]) -> (u64, u64, *mut u8) {
    let mut buf_info = [0u8; 56];
    buf_info[0..4].copy_from_slice(&12u32.to_le_bytes());
    buf_info[24..32].copy_from_slice(&(48u64).to_le_bytes());
    buf_info[32..36].copy_from_slice(&0x80u32.to_le_bytes()); // VERTEX_BUFFER
    let mut vbuf: u64 = 0;
    unsafe {
        assert_eq!(vkCreateBuffer(device, buf_info.as_ptr() as *const _, std::ptr::null(), &mut vbuf), 0);
    }
    let mut alloc = [0u8; 32];
    alloc[0..4].copy_from_slice(&5u32.to_le_bytes());
    alloc[16..24].copy_from_slice(&(48u64).to_le_bytes());
    let mut vmem: u64 = 0;
    unsafe {
        assert_eq!(vkAllocateMemory(device, alloc.as_ptr() as *const _, std::ptr::null(), &mut vmem), 0);
        assert_eq!(vkBindBufferMemory(device, vbuf, vmem, 0), 0);
    }
    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
    unsafe {
        assert_eq!(vkMapMemory(device, vmem, 0, u64::MAX, 0, &mut ptr), 0);
    }
    let dst_ptr = ptr as *mut u8;
    write_verts_to_ptr(dst_ptr, initial_verts);
    (vbuf, vmem, dst_ptr)
}

fn write_verts_to_ptr(dst_ptr: *mut u8, verts: [[f32; 3]; 3]) {
    let dst = unsafe { std::slice::from_raw_parts_mut(dst_ptr, 36) };
    let mut off = 0;
    for v in verts {
        for f in v {
            dst[off..off + 4].copy_from_slice(&f.to_le_bytes());
            off += 4;
        }
    }
}

fn create_8x8_color_target(device: VkDevice) -> (u64, u64, u64) {
    let mut img_info = [0u8; 88];
    img_info[0..4].copy_from_slice(&14u32.to_le_bytes());
    img_info[24..28].copy_from_slice(&37u32.to_le_bytes()); // R8G8B8A8_UNORM
    img_info[28..32].copy_from_slice(&8u32.to_le_bytes());
    img_info[32..36].copy_from_slice(&8u32.to_le_bytes());
    img_info[36..40].copy_from_slice(&1u32.to_le_bytes());
    img_info[40..44].copy_from_slice(&1u32.to_le_bytes());
    img_info[44..48].copy_from_slice(&1u32.to_le_bytes());
    img_info[56..60].copy_from_slice(&0x10u32.to_le_bytes()); // COLOR_ATTACHMENT
    let mut color_img: u64 = 0;
    unsafe {
        assert_eq!(vkCreateImage(device, img_info.as_ptr() as *const _, std::ptr::null(), &mut color_img), 0);
    }
    let mut req = ash::vk::MemoryRequirements::default();
    unsafe { vkGetImageMemoryRequirements(device, color_img, &mut req); }
    let mut imem_alloc = [0u8; 32];
    imem_alloc[0..4].copy_from_slice(&5u32.to_le_bytes());
    imem_alloc[16..24].copy_from_slice(&req.size.to_le_bytes());
    let mut imem: u64 = 0;
    unsafe {
        assert_eq!(vkAllocateMemory(device, imem_alloc.as_ptr() as *const _, std::ptr::null(), &mut imem), 0);
        assert_eq!(vkBindImageMemory(device, color_img, imem, 0), 0);
    }
    let mut view_info = [0u8; 80];
    view_info[0..4].copy_from_slice(&15u32.to_le_bytes());
    view_info[24..32].copy_from_slice(&color_img.to_le_bytes());
    let mut color_view: u64 = 0;
    unsafe {
        assert_eq!(vkCreateImageView(device, view_info.as_ptr() as *const _, std::ptr::null(), &mut color_view), 0);
    }
    (color_img, imem, color_view)
}

fn create_simple_rp_and_fb(device: VkDevice, color_view: u64) -> (u64, u64) {
    let mut rp_info = [0u8; 64];
    rp_info[0..4].copy_from_slice(&38u32.to_le_bytes());
    let mut render_pass: u64 = 0;
    unsafe {
        assert_eq!(vkCreateRenderPass(device, rp_info.as_ptr() as *const _, std::ptr::null(), &mut render_pass), 0);
    }
    let mut fb_info = [0u8; 64];
    fb_info[0..4].copy_from_slice(&37u32.to_le_bytes());
    fb_info[24..32].copy_from_slice(&render_pass.to_le_bytes());
    fb_info[32..36].copy_from_slice(&1u32.to_le_bytes());
    let atts = [color_view];
    fb_info[40..48].copy_from_slice(&(atts.as_ptr() as u64).to_le_bytes());
    fb_info[48..52].copy_from_slice(&8u32.to_le_bytes());
    fb_info[52..56].copy_from_slice(&8u32.to_le_bytes());
    let mut framebuffer: u64 = 0;
    unsafe {
        assert_eq!(vkCreateFramebuffer(device, fb_info.as_ptr() as *const _, std::ptr::null(), &mut framebuffer), 0);
    }
    (render_pass, framebuffer)
}

fn alloc_cmdbuf(device: VkDevice) -> (u64, VkCommandBuffer) {
    let mut pool: u64 = 0;
    unsafe { assert_eq!(vkCreateCommandPool(device, std::ptr::null(), std::ptr::null(), &mut pool), 0); }
    let mut cb_info = [0u8; 40];
    cb_info[0..4].copy_from_slice(&40u32.to_le_bytes());
    cb_info[16..24].copy_from_slice(&pool.to_le_bytes());
    cb_info[28..32].copy_from_slice(&1u32.to_le_bytes());
    let mut cbs: [VkCommandBuffer; 1] = [std::ptr::null_mut(); 1];
    unsafe { assert_eq!(vkAllocateCommandBuffers(device, cb_info.as_ptr() as *const _, cbs.as_mut_ptr()), 0); }
    (pool, cbs[0])
}

fn submit_cb(queue: VkQueue, cb: VkCommandBuffer) -> i32 {
    let mut submit = [0u8; 72];
    submit[0..4].copy_from_slice(&4u32.to_le_bytes());
    submit[40..44].copy_from_slice(&1u32.to_le_bytes());
    let cb_arr = [cb];
    submit[48..56].copy_from_slice(&(cb_arr.as_ptr() as u64).to_le_bytes());
    unsafe { vkQueueSubmit(queue, 1, submit.as_ptr() as *const _, std::ptr::null_mut()) }
}

fn read_8x8_image(backend: &Tier2Backend) -> Option<Vec<u8>> {
    for raw in 1u32..128 {
        let id = aqueduct_gpu::ids::ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, raw);
        if let Some(px) = backend.read_image_pixels(id) {
            if px.len() == 8 * 8 * 4 {
                return Some(px);
            }
        }
    }
    None
}

fn create_simple_gfx_pipeline(device: VkDevice, cache: u64, vs_mod: u64, fs_mod: u64) -> u64 {
    use ash::vk;
    use ash::vk::Handle;
    let vs_stage = vk::PipelineShaderStageCreateInfo {
        s_type: vk::StructureType::PIPELINE_SHADER_STAGE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: vk::PipelineShaderStageCreateFlags::empty(),
        stage: vk::ShaderStageFlags::VERTEX,
        module: vk::ShaderModule::from_raw(vs_mod),
        p_name: b"main\0".as_ptr() as *const std::ffi::c_char,
        p_specialization_info: std::ptr::null(),
        _marker: std::marker::PhantomData,
    };
    let fs_stage = vk::PipelineShaderStageCreateInfo {
        s_type: vk::StructureType::PIPELINE_SHADER_STAGE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: vk::PipelineShaderStageCreateFlags::empty(),
        stage: vk::ShaderStageFlags::FRAGMENT,
        module: vk::ShaderModule::from_raw(fs_mod),
        p_name: b"main\0".as_ptr() as *const std::ffi::c_char,
        p_specialization_info: std::ptr::null(),
        _marker: std::marker::PhantomData,
    };
    let stages = [vs_stage, fs_stage];
    let bindings = [vk::VertexInputBindingDescription {
        binding: 0,
        stride: 12,
        input_rate: vk::VertexInputRate::VERTEX,
    }];
    let attributes = [vk::VertexInputAttributeDescription {
        location: 0,
        binding: 0,
        format: vk::Format::R32G32B32_SFLOAT,
        offset: 0,
    }];
    let vi = vk::PipelineVertexInputStateCreateInfo {
        s_type: vk::StructureType::PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: vk::PipelineVertexInputStateCreateFlags::empty(),
        vertex_binding_description_count: bindings.len() as u32,
        p_vertex_binding_descriptions: bindings.as_ptr(),
        vertex_attribute_description_count: attributes.len() as u32,
        p_vertex_attribute_descriptions: attributes.as_ptr(),
        _marker: std::marker::PhantomData,
    };
    let info = vk::GraphicsPipelineCreateInfo {
        s_type: vk::StructureType::GRAPHICS_PIPELINE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: vk::PipelineCreateFlags::empty(),
        stage_count: stages.len() as u32,
        p_stages: stages.as_ptr(),
        p_vertex_input_state: &vi,
        p_input_assembly_state: std::ptr::null(),
        p_tessellation_state: std::ptr::null(),
        p_viewport_state: std::ptr::null(),
        p_rasterization_state: std::ptr::null(),
        p_multisample_state: std::ptr::null(),
        p_depth_stencil_state: std::ptr::null(),
        p_color_blend_state: std::ptr::null(),
        p_dynamic_state: std::ptr::null(),
        layout: vk::PipelineLayout::null(),
        render_pass: vk::RenderPass::null(),
        subpass: 0,
        base_pipeline_handle: vk::Pipeline::null(),
        base_pipeline_index: 0,
        _marker: std::marker::PhantomData,
    };
    let mut pipeline: u64 = 0;
    unsafe {
        assert_eq!(
            vkCreateGraphicsPipelines(
                device,
                cache,
                1,
                &info as *const _ as *const std::ffi::c_void,
                std::ptr::null(),
                &mut pipeline,
            ),
            0
        );
    }
    assert!(pipeline != 0);
    pipeline
}

/// Fragment shader reading a `vec4` push constant at offset 0.
fn build_pc_color_fs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let f32_ty = b.type_float(32, None);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let pc_block = b.type_struct(vec![vec4]);
    b.decorate(pc_block, Decoration::Block, vec![]);
    b.member_decorate(
        pc_block,
        0,
        Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)],
    );
    let ptr_pc_block = b.type_pointer(None, StorageClass::PushConstant, pc_block);
    let ptr_pc_vec4 = b.type_pointer(None, StorageClass::PushConstant, vec4);
    let pc_var = b.variable(ptr_pc_block, None, StorageClass::PushConstant, None);

    let ptr_out = b.type_pointer(None, StorageClass::Output, vec4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![rspirv::dr::Operand::LiteralBit32(0)]);

    let c_zero = b.constant_bit32(u32_ty, 0);

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let src = b.access_chain(ptr_pc_vec4, None, pc_var, vec![c_zero]).unwrap();
    let color = b.load(vec4, None, src, None, vec![]).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out, pc_var]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

/// Compute SPIR-V writing `SpecId=0` u32 to SSBO[0].
fn build_spec_const_write_cs(default_value: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel, FunctionControl,
        MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 3);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let u32_ty = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let ssbo_struct = b.type_struct(vec![u32_ty]);
    b.decorate(ssbo_struct, Decoration::Block, vec![]);
    b.member_decorate(ssbo_struct, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_s = b.type_pointer(None, StorageClass::StorageBuffer, ssbo_struct);
    let ptr_u = b.type_pointer(None, StorageClass::StorageBuffer, u32_ty);
    let ssbo = b.variable(ptr_s, None, StorageClass::StorageBuffer, None);
    b.decorate(ssbo, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(ssbo, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let sc = b.spec_constant_bit32(u32_ty, default_value);
    b.decorate(sc, Decoration::SpecId, vec![Operand::LiteralBit32(0)]);
    let c_zero = b.constant_bit32(u32_ty, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let dst = b.access_chain(ptr_u, None, ssbo, vec![c_zero]).unwrap();
    b.store(dst, sc, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::GLCompute, main, "main", vec![ssbo]);
    b.execution_mode(main, ExecutionMode::LocalSize, [1u32, 1, 1]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    bytes
}

#[test]
fn multi_submit_immutable_buffers_and_pipeline_reuse() {
    let daemon = TestDaemon::start("p2_reuse");
    let (instance, pd) = create_instance_and_pd();
    let (device, queue) = create_device_and_queue(pd);

    let vs_spv = build_passthrough_vs();
    let fs_spv = build_constant_color_fs([1.0, 0.2, 0.2, 1.0]);
    let vs_mod = make_shader_module(device, &vs_spv);
    let fs_mod = make_shader_module(device, &fs_spv);
    // Duplicate shader module hits DeviceShaderCache.
    let fs_mod_dup = make_shader_module(device, &fs_spv);
    assert!(fs_mod_dup != 0 && fs_mod_dup != fs_mod);

    let stats_shader = unsafe { device_residency_stats(device) };
    assert_eq!(stats_shader.shader_cache_misses, 2);
    assert_eq!(stats_shader.shader_cache_hits, 1);

    let pipeline1 = create_simple_gfx_pipeline(device, 0, vs_mod, fs_mod);
    let pipeline2 = create_simple_gfx_pipeline(device, 0, vs_mod, fs_mod_dup);
    assert_ne!(pipeline1, pipeline2);

    let stats_pipe = unsafe { device_residency_stats(device) };
    assert_eq!(stats_pipe.daemon_pipeline_reuses, 1, "identical graphics pipeline should reuse live daemon id");

    let (vbuf, _vmem, _vptr) = create_mapped_vertex_buffer(
        device,
        [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]],
    );
    let (_img, _imem, view) = create_8x8_color_target(device);
    let (rp, fb) = create_simple_rp_and_fb(device, view);
    let (_cpool, cb) = alloc_cmdbuf(device);

    unsafe {
        use ash::vk;
        vkBeginCommandBuffer(cb, std::ptr::null());
        let mut rpb = [0u8; 64];
        rpb[0..4].copy_from_slice(&43u32.to_le_bytes());
        rpb[16..24].copy_from_slice(&rp.to_le_bytes());
        rpb[24..32].copy_from_slice(&fb.to_le_bytes());
        rpb[48..52].copy_from_slice(&1u32.to_le_bytes());
        let clear: [f32; 4] = [0.0, 0.0, 0.0, 0.0];
        rpb[56..64].copy_from_slice(&(clear.as_ptr() as u64).to_le_bytes());
        vkCmdBeginRenderPass(cb, rpb.as_ptr() as *const _, 0);
        vkCmdBindPipeline(cb, 0, pipeline2);
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0 };
        vkCmdSetViewport(cb, 0, 1, &vp);
        let sc = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 8, height: 8 } };
        vkCmdSetScissor(cb, 0, 1, &sc);
        let vbufs = [vbuf];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb, 3, 1, 0, 0);
        vkCmdEndRenderPass(cb);
        vkEndCommandBuffer(cb);
    }

    // Submit #1: uploads initial mapped vertex buffer once.
    assert_eq!(submit_cb(queue, cb), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));
    let px1 = read_8x8_image(&daemon.tier2_backend).expect("8x8 render target pixels");
    let stats_1 = unsafe { device_residency_stats(device) };
    assert!(stats_1.buffer_uploads_sent >= 1);

    // Destroy pipeline1 alias; pipeline2 holds refcount=1 so daemon pipeline stays alive.
    unsafe { vkDestroyPipeline(device, pipeline1, std::ptr::null()); }

    // Submit #2 with unchanged persistently mapped vertex buffer -> skips re-upload.
    assert_eq!(submit_cb(queue, cb), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));
    let px2 = read_8x8_image(&daemon.tier2_backend).expect("8x8 render target pixels after 2nd submit");
    let stats_2 = unsafe { device_residency_stats(device) };

    assert_eq!(px1, px2, "repeated submit output must be bit-identical");
    assert_eq!(stats_2.buffer_uploads_sent, stats_1.buffer_uploads_sent, "immutable mapped buffer must not re-upload");
    assert!(stats_2.buffer_uploads_skipped > stats_1.buffer_uploads_skipped);

    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [px2[i], px2[i + 1], px2[i + 2], px2[i + 3]]
    };
    assert_eq!(px(3, 3), [255, 51, 51, 255]);
    assert_eq!(px(0, 0), [0, 0, 0, 0]);

    unsafe {
        vkDestroyPipeline(device, pipeline2, std::ptr::null());
        vkDestroyDevice(device, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}

#[test]
fn explicit_buffer_update_invalidation_and_flush_propagates_across_submits() {
    let daemon = TestDaemon::start("p2_flush");
    let (instance, pd) = create_instance_and_pd();
    let (device, queue) = create_device_and_queue(pd);

    let vs_mod = make_shader_module(device, &build_passthrough_vs());
    let fs_mod = make_shader_module(device, &build_constant_color_fs([0.2, 0.8, 0.4, 1.0]));
    let pipeline = create_simple_gfx_pipeline(device, 0, vs_mod, fs_mod);

    // Submit #1: right-half triangle only (x in [0.05, 0.95]), leaves x=2 clear.
    let (vbuf, vmem, vptr) = create_mapped_vertex_buffer(
        device,
        [[0.05_f32, -0.95, 0.0], [0.95, -0.95, 0.0], [0.95, 0.95, 0.0]],
    );
    let (_img, _imem, view) = create_8x8_color_target(device);
    let (rp, fb) = create_simple_rp_and_fb(device, view);
    let (_cpool, cb) = alloc_cmdbuf(device);

    unsafe {
        use ash::vk;
        vkBeginCommandBuffer(cb, std::ptr::null());
        let mut rpb = [0u8; 64];
        rpb[0..4].copy_from_slice(&43u32.to_le_bytes());
        rpb[16..24].copy_from_slice(&rp.to_le_bytes());
        rpb[24..32].copy_from_slice(&fb.to_le_bytes());
        rpb[48..52].copy_from_slice(&1u32.to_le_bytes());
        let clear: [f32; 4] = [0.0, 0.0, 0.0, 0.0];
        rpb[56..64].copy_from_slice(&(clear.as_ptr() as u64).to_le_bytes());
        vkCmdBeginRenderPass(cb, rpb.as_ptr() as *const _, 0);
        vkCmdBindPipeline(cb, 0, pipeline);
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0 };
        vkCmdSetViewport(cb, 0, 1, &vp);
        let sc = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 8, height: 8 } };
        vkCmdSetScissor(cb, 0, 1, &sc);
        let vbufs = [vbuf];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb, 3, 1, 0, 0);
        vkCmdEndRenderPass(cb);
        vkEndCommandBuffer(cb);
    }

    assert_eq!(submit_cb(queue, cb), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));
    let px_first = read_8x8_image(&daemon.tier2_backend).unwrap();
    let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    };
    assert_eq!(px(&px_first, 2, 4), [0, 0, 0, 0], "left side must start cleared");
    assert_eq!(px(&px_first, 6, 4), [51, 204, 102, 255], "right triangle should render");

    let stats_before_update = unsafe { device_residency_stats(device) };

    // Update mapped buffer in-place to left-half triangle + explicit vkFlushMappedMemoryRanges.
    write_verts_to_ptr(vptr, [[-0.95_f32, -0.95, 0.0], [-0.05, -0.95, 0.0], [-0.05, 0.95, 0.0]]);
    // VkMappedMemoryRange: sType@0=6, memory@16, offset@24=0, size@32=u64::MAX
    let mut range = [0u8; 40];
    range[0..4].copy_from_slice(&6u32.to_le_bytes());
    range[16..24].copy_from_slice(&vmem.to_le_bytes());
    range[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
    unsafe {
        assert_eq!(vkFlushMappedMemoryRanges(device, 1, range.as_ptr() as *const _), 0);
        assert_eq!(vkInvalidateMappedMemoryRanges(device, 1, range.as_ptr() as *const _), 0);
    }
    let stats_after_flush = unsafe { device_residency_stats(device) };
    assert!(stats_after_flush.buffer_uploads_sent > stats_before_update.buffer_uploads_sent);

    assert_eq!(submit_cb(queue, cb), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));
    let px_second = read_8x8_image(&daemon.tier2_backend).unwrap();
    assert_eq!(px(&px_second, 2, 4), [51, 204, 102, 255], "updated vertex buffer must draw left triangle");
    assert_eq!(px(&px_second, 6, 4), [0, 0, 0, 0], "right side must now be cleared");

    unsafe {
        vkDestroyDevice(device, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}

#[test]
fn pipeline_cache_persistence_corruption_rejection_and_spec_overrides() {
    let daemon = TestDaemon::start("p2_cache_spec");
    let (instance, pd) = create_instance_and_pd();
    let (device1, queue1) = create_device_and_queue(pd);

    let cs_spv = build_spec_const_write_cs(0xDEFA_0017);
    let cs_mod1 = make_shader_module(device1, &cs_spv);

    // Create pipeline cache on device1.
    let cache_ci = ash::vk::PipelineCacheCreateInfo {
        s_type: ash::vk::StructureType::PIPELINE_CACHE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: ash::vk::PipelineCacheCreateFlags::empty(),
        initial_data_size: 0,
        p_initial_data: std::ptr::null(),
        _marker: std::marker::PhantomData,
    };
    let mut cache1: u64 = 0;
    unsafe { assert_eq!(vkCreatePipelineCache(device1, &cache_ci as *const _ as *const _, std::ptr::null(), &mut cache1), 0); }
    assert!(cache1 != 0);

    let make_spec_compute = |dev: VkDevice, cache: u64, module: u64, val: u32| -> u64 {
        use ash::vk;
        use ash::vk::Handle;
        let entry = vk::SpecializationMapEntry { constant_id: 0, offset: 0, size: 4 };
        let data = val.to_le_bytes();
        let spec = vk::SpecializationInfo {
            map_entry_count: 1,
            p_map_entries: &entry,
            data_size: 4,
            p_data: data.as_ptr() as *const std::ffi::c_void,
            _marker: std::marker::PhantomData,
        };
        let stage = vk::PipelineShaderStageCreateInfo {
            s_type: vk::StructureType::PIPELINE_SHADER_STAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: vk::PipelineShaderStageCreateFlags::empty(),
            stage: vk::ShaderStageFlags::COMPUTE,
            module: vk::ShaderModule::from_raw(module),
            p_name: b"main\0".as_ptr() as *const std::ffi::c_char,
            p_specialization_info: &spec,
            _marker: std::marker::PhantomData,
        };
        let info = vk::ComputePipelineCreateInfo {
            s_type: vk::StructureType::COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: vk::PipelineCreateFlags::empty(),
            stage,
            layout: vk::PipelineLayout::null(),
            base_pipeline_handle: vk::Pipeline::null(),
            base_pipeline_index: 0,
            _marker: std::marker::PhantomData,
        };
        let mut p: u64 = 0;
        unsafe {
            assert_eq!(vkCreateComputePipelines(dev, cache, 1, &info as *const _ as *const _, std::ptr::null(), &mut p), 0);
        }
        p
    };

    let pipe_a = make_spec_compute(device1, cache1, cs_mod1, 0x1111_2222);
    let pipe_b = make_spec_compute(device1, cache1, cs_mod1, 0x3333_4444);
    assert_ne!(pipe_a, pipe_b);
    thread::sleep(Duration::from_millis(150));

    let (_cpool, cb_a) = alloc_cmdbuf(device1);
    let (_cpool2, cb_b) = alloc_cmdbuf(device1);
    for (cb, pipe) in [(cb_a, pipe_a), (cb_b, pipe_b)] {
        unsafe {
            vkBeginCommandBuffer(cb, std::ptr::null());
            vkCmdBindPipeline(cb, 1, pipe);
            vkCmdDispatch(cb, 1, 1, 1);
            vkEndCommandBuffer(cb);
        }
    }

    assert_eq!(submit_cb(queue1, cb_a), 0);
    unsafe { vkQueueWaitIdle(queue1); }
    thread::sleep(Duration::from_millis(200));
    let out_a = daemon.tier2_backend.compute_output_bytes().unwrap();
    assert_eq!(u32::from_le_bytes(out_a[0..4].try_into().unwrap()), 0x1111_2222);

    assert_eq!(submit_cb(queue1, cb_b), 0);
    unsafe { vkQueueWaitIdle(queue1); }
    thread::sleep(Duration::from_millis(200));
    let out_b = daemon.tier2_backend.compute_output_bytes().unwrap();
    assert_eq!(u32::from_le_bytes(out_b[0..4].try_into().unwrap()), 0x3333_4444);

    // Serialize cache1; verify VK_INCOMPLETE (5) when buffer too small.
    let mut data_sz: usize = 0;
    unsafe {
        assert_eq!(vkGetPipelineCacheData(device1, cache1, &mut data_sz, std::ptr::null_mut()), 0);
    }
    assert!(data_sz > 32);
    let mut small = vec![0u8; data_sz - 1];
    let mut small_sz = small.len();
    let res = unsafe { vkGetPipelineCacheData(device1, cache1, &mut small_sz, small.as_mut_ptr() as *mut _) };
    assert_eq!(res, 5, "undersized buffer must return VK_INCOMPLETE (5)");

    let mut blob = vec![0u8; data_sz];
    let mut full_sz = blob.len();
    unsafe {
        assert_eq!(vkGetPipelineCacheData(device1, cache1, &mut full_sz, blob.as_mut_ptr() as *mut _), 0);
    }
    assert_eq!(full_sz, data_sz);

    // Second independent device loads corrupted blob (must safely start empty) and valid blob + merge.
    let (device2, queue2) = create_device_and_queue(pd);
    let cs_mod2 = make_shader_module(device2, &cs_spv);

    let mut corrupt = blob.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    let bad_ci = ash::vk::PipelineCacheCreateInfo {
        s_type: ash::vk::StructureType::PIPELINE_CACHE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: ash::vk::PipelineCacheCreateFlags::empty(),
        initial_data_size: corrupt.len(),
        p_initial_data: corrupt.as_ptr() as *const _,
        _marker: std::marker::PhantomData,
    };
    let mut bad_cache: u64 = 0;
    unsafe {
        assert_eq!(vkCreatePipelineCache(device2, &bad_ci as *const _ as *const _, std::ptr::null(), &mut bad_cache), 0);
    }

    let good_ci = ash::vk::PipelineCacheCreateInfo {
        s_type: ash::vk::StructureType::PIPELINE_CACHE_CREATE_INFO,
        p_next: std::ptr::null(),
        flags: ash::vk::PipelineCacheCreateFlags::empty(),
        initial_data_size: blob.len(),
        p_initial_data: blob.as_ptr() as *const _,
        _marker: std::marker::PhantomData,
    };
    let mut cache2: u64 = 0;
    unsafe {
        assert_eq!(vkCreatePipelineCache(device2, &good_ci as *const _ as *const _, std::ptr::null(), &mut cache2), 0);
    }

    let mut merged_cache: u64 = 0;
    unsafe {
        assert_eq!(vkCreatePipelineCache(device2, &cache_ci as *const _ as *const _, std::ptr::null(), &mut merged_cache), 0);
        let srcs = [bad_cache, cache2];
        assert_eq!(vkMergePipelineCaches(device2, merged_cache, 2, srcs.as_ptr()), 0);
    }

    let pipe2_a = make_spec_compute(device2, merged_cache, cs_mod2, 0x1111_2222);
    let stats2 = unsafe { device_residency_stats(device2) };
    assert!(stats2.pipeline_cache_hits >= 1, "merged persisted cache should register cache hit");

    let (_cpool3, cb2) = alloc_cmdbuf(device2);
    unsafe {
        vkBeginCommandBuffer(cb2, std::ptr::null());
        vkCmdBindPipeline(cb2, 1, pipe2_a);
        vkCmdDispatch(cb2, 1, 1, 1);
        vkEndCommandBuffer(cb2);
    }
    assert_eq!(submit_cb(queue2, cb2), 0);
    unsafe { vkQueueWaitIdle(queue2); }
    thread::sleep(Duration::from_millis(200));
    let out2 = daemon.tier2_backend.compute_output_bytes().unwrap();
    assert_eq!(u32::from_le_bytes(out2[0..4].try_into().unwrap()), 0x1111_2222);

    unsafe {
        vkDestroyPipelineCache(device1, cache1, std::ptr::null());
        vkDestroyPipelineCache(device2, bad_cache, std::ptr::null());
        vkDestroyPipelineCache(device2, cache2, std::ptr::null());
        vkDestroyPipelineCache(device2, merged_cache, std::ptr::null());
        vkDestroyDevice(device2, std::ptr::null());
        vkDestroyDevice(device1, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}

#[test]
fn push_constant_partial_patch_dedup_and_dynamic_rendering_load_op_persist() {
    let daemon = TestDaemon::start("p2_pc_load");
    let (instance, pd) = create_instance_and_pd();
    let (device, queue) = create_device_and_queue(pd);

    let vs_mod = make_shader_module(device, &build_passthrough_vs());
    let fs_mod = make_shader_module(device, &build_pc_color_fs());
    let pipeline = create_simple_gfx_pipeline(device, 0, vs_mod, fs_mod);

    let mut pl_layout: u64 = 0;
    unsafe { assert_eq!(vkCreatePipelineLayout(device, std::ptr::null(), std::ptr::null(), &mut pl_layout), 0); }

    let (vbuf_left, _vmem1, _) = create_mapped_vertex_buffer(
        device,
        [[-0.95_f32, -0.95, 0.0], [-0.05, -0.95, 0.0], [-0.05, 0.95, 0.0]],
    );
    let (vbuf_right, _vmem2, _) = create_mapped_vertex_buffer(
        device,
        [[0.05_f32, -0.95, 0.0], [0.95, -0.95, 0.0], [0.95, 0.95, 0.0]],
    );
    let (_img, _imem, view) = create_8x8_color_target(device);

    // Submit #1: dynamic rendering CLEAR to [0,0,0,0], draw left triangle red via partial push constant patches.
    let (_cpool1, cb1) = alloc_cmdbuf(device);
    unsafe {
        use ash::vk;
        vkBeginCommandBuffer(cb1, std::ptr::null());

        let mut att = [0u8; 72];
        att[0..4].copy_from_slice(&1_000_044_000u32.to_le_bytes());
        att[16..24].copy_from_slice(&view.to_le_bytes());
        att[44..48].copy_from_slice(&1u32.to_le_bytes()); // LOAD_OP_CLEAR
        for i in 0..4 {
            att[52 + i * 4..56 + i * 4].copy_from_slice(&0.0f32.to_le_bytes());
        }
        let mut ri = [0u8; 72];
        ri[0..4].copy_from_slice(&1_000_044_002u32.to_le_bytes());
        ri[44..48].copy_from_slice(&1u32.to_le_bytes());
        ri[48..56].copy_from_slice(&(att.as_ptr() as u64).to_le_bytes());
        vkCmdBeginRendering(cb1, ri.as_ptr() as *const _);

        vkCmdBindPipeline(cb1, 0, pipeline);
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0 };
        vkCmdSetViewport(cb1, 0, 1, &vp);
        let sc = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 8, height: 8 } };
        vkCmdSetScissor(cb1, 0, 1, &sc);

        // Seed [0, 0, 0, 1], patch offset 0 R=1.0 -> [1,0,0,1], then duplicate identical patch (must dedup!).
        let base_pc: [f32; 4] = [0.0, 0.0, 0.0, 1.0];
        let one: [f32; 1] = [1.0];
        vkCmdPushConstants(cb1, pl_layout, 0x10, 0, 16, base_pc.as_ptr() as *const _);
        vkCmdPushConstants(cb1, pl_layout, 0x10, 0, 4, one.as_ptr() as *const _);
        vkCmdPushConstants(cb1, pl_layout, 0x10, 0, 4, one.as_ptr() as *const _);

        let vbufs = [vbuf_left];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb1, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb1, 3, 1, 0, 0);
        vkCmdEndRendering(cb1);
        vkEndCommandBuffer(cb1);
    }

    let stats_pc = unsafe { device_residency_stats(device) };
    assert!(stats_pc.push_constant_reuses >= 1, "identical push constant update should deduplicate");

    assert_eq!(submit_cb(queue, cb1), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));

    // Submit #2: dynamic rendering LOAD (loadOp = 0), draw right triangle green [0, 1, 0, 1].
    let (_cpool2, cb2) = alloc_cmdbuf(device);
    unsafe {
        use ash::vk;
        vkBeginCommandBuffer(cb2, std::ptr::null());

        let mut att = [0u8; 72];
        att[0..4].copy_from_slice(&1_000_044_000u32.to_le_bytes());
        att[16..24].copy_from_slice(&view.to_le_bytes());
        att[44..48].copy_from_slice(&0u32.to_le_bytes()); // LOAD_OP_LOAD (preserve prior frame)
        let mut ri = [0u8; 72];
        ri[0..4].copy_from_slice(&1_000_044_002u32.to_le_bytes());
        ri[44..48].copy_from_slice(&1u32.to_le_bytes());
        ri[48..56].copy_from_slice(&(att.as_ptr() as u64).to_le_bytes());
        vkCmdBeginRendering(cb2, ri.as_ptr() as *const _);

        vkCmdBindPipeline(cb2, 0, pipeline);
        let vp = vk::Viewport { x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0 };
        vkCmdSetViewport(cb2, 0, 1, &vp);
        let sc = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: 8, height: 8 } };
        vkCmdSetScissor(cb2, 0, 1, &sc);

        let green_pc: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
        vkCmdPushConstants(cb2, pl_layout, 0x10, 0, 16, green_pc.as_ptr() as *const _);
        let vbufs = [vbuf_right];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb2, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb2, 3, 1, 0, 0);
        vkCmdEndRendering(cb2);
        vkEndCommandBuffer(cb2);
    }

    assert_eq!(submit_cb(queue, cb2), 0);
    unsafe { vkQueueWaitIdle(queue); }
    thread::sleep(Duration::from_millis(200));

    let pixels = read_8x8_image(&daemon.tier2_backend).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    assert_eq!(px(2, 4), [255, 0, 0, 255], "red pixels from submit #1 must persist across loadOp=LOAD submit #2");
    assert_eq!(px(6, 4), [0, 255, 0, 255], "green pixels from submit #2 must draw");
    assert_eq!(px(0, 7), [0, 0, 0, 0], "untouched corner stays transparent");

    unsafe {
        vkDestroyDevice(device, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}

#[test]
fn destruction_safety_negative_bounds_and_independent_contexts() {
    let _daemon = TestDaemon::start("p2_neg");
    let (instance, pd) = create_instance_and_pd();
    let (dev_a, queue_a) = create_device_and_queue(pd);
    let (dev_b, queue_b) = create_device_and_queue(pd);

    let vs_spv = build_passthrough_vs();
    let fs_spv = build_constant_color_fs([0.5, 0.5, 1.0, 1.0]);
    let vs_a = make_shader_module(dev_a, &vs_spv);
    let fs_a = make_shader_module(dev_a, &fs_spv);
    let pipe_a = create_simple_gfx_pipeline(dev_a, 0, vs_a, fs_a);
    let (vbuf_a, vmem_a, _) = create_mapped_vertex_buffer(
        dev_a,
        [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]],
    );
    let (img_a, _imem_a, view_a) = create_8x8_color_target(dev_a);
    let (rp_a, fb_a) = create_simple_rp_and_fb(dev_a, view_a);
    let (_pool_a, cb_a) = alloc_cmdbuf(dev_a);

    // Record oversized push constant -> ignored safely without panic or oversized wire op.
    unsafe {
        vkBeginCommandBuffer(cb_a, std::ptr::null());
        let len_before = atrium_vk_icd::cmdbuf_recorded_bytes(cb_a).len();
        let junk = [0u8; 8];
        vkCmdPushConstants(cb_a, 0, 0x10, 124, 8, junk.as_ptr() as *const _);
        assert_eq!(atrium_vk_icd::cmdbuf_recorded_bytes(cb_a).len(), len_before);

        let mut rpb = [0u8; 64];
        rpb[0..4].copy_from_slice(&43u32.to_le_bytes());
        rpb[16..24].copy_from_slice(&rp_a.to_le_bytes());
        rpb[24..32].copy_from_slice(&fb_a.to_le_bytes());
        rpb[48..52].copy_from_slice(&1u32.to_le_bytes());
        vkCmdBeginRenderPass(cb_a, rpb.as_ptr() as *const _, 0);
        vkCmdBindPipeline(cb_a, 0, pipe_a);
        let vbufs = [vbuf_a];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb_a, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb_a, 3, 1, 0, 0);
        vkCmdEndRenderPass(cb_a);
        vkEndCommandBuffer(cb_a);
    }

    // Negative bounded-count API checks (no panic, error codes returned).
    unsafe {
        assert!(vkFlushMappedMemoryRanges(dev_a, 2000, std::ptr::null()) < 0);
        assert!(vkQueueSubmit(queue_a, 2000, std::ptr::null(), std::ptr::null_mut()) < 0);
        let entry = ash::vk::SpecializationMapEntry { constant_id: 0, offset: 0, size: 4 };
        let spec = ash::vk::SpecializationInfo {
            map_entry_count: 2000,
            p_map_entries: &entry,
            data_size: 4,
            p_data: [0u8; 4].as_ptr() as *const _,
            _marker: std::marker::PhantomData,
        };
        let stage = ash::vk::PipelineShaderStageCreateInfo {
            s_type: ash::vk::StructureType::PIPELINE_SHADER_STAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: ash::vk::PipelineShaderStageCreateFlags::empty(),
            stage: ash::vk::ShaderStageFlags::COMPUTE,
            module: ash::vk::Handle::from_raw(make_shader_module(dev_a, &build_spec_const_write_cs(1))),
            p_name: b"main\0".as_ptr() as *const std::ffi::c_char,
            p_specialization_info: &spec,
            _marker: std::marker::PhantomData,
        };
        let ci = ash::vk::ComputePipelineCreateInfo {
            s_type: ash::vk::StructureType::COMPUTE_PIPELINE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: ash::vk::PipelineCreateFlags::empty(),
            stage,
            layout: ash::vk::PipelineLayout::null(),
            base_pipeline_handle: ash::vk::Pipeline::null(),
            base_pipeline_index: 0,
            _marker: std::marker::PhantomData,
        };
        let mut bad_p: u64 = 0;
        let err = vkCreateComputePipelines(dev_a, 0, 1, &ci as *const _ as *const _, std::ptr::null(), &mut bad_p);
        assert!(err < 0 && bad_p == 0);
    }

    // Re-submit after vkDestroyBuffer -> VK_ERROR_DEVICE_LOST (-4).
    unsafe { vkDestroyBuffer(dev_a, vbuf_a, std::ptr::null()); }
    assert_eq!(submit_cb(queue_a, cb_a), -4);

    // Separate cb on dev_a: destroy image -> -4, destroy pipeline -> -4, free memory -> -4.
    let (vbuf_a2, vmem_a2, _) = create_mapped_vertex_buffer(
        dev_a,
        [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]],
    );
    let (_pool_a2, cb_a2) = alloc_cmdbuf(dev_a);
    unsafe {
        vkBeginCommandBuffer(cb_a2, std::ptr::null());
        let mut rpb = [0u8; 64];
        rpb[0..4].copy_from_slice(&43u32.to_le_bytes());
        rpb[16..24].copy_from_slice(&rp_a.to_le_bytes());
        rpb[24..32].copy_from_slice(&fb_a.to_le_bytes());
        rpb[48..52].copy_from_slice(&1u32.to_le_bytes());
        vkCmdBeginRenderPass(cb_a2, rpb.as_ptr() as *const _, 0);
        vkCmdBindPipeline(cb_a2, 0, pipe_a);
        let vbufs = [vbuf_a2];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb_a2, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb_a2, 3, 1, 0, 0);
        vkCmdEndRenderPass(cb_a2);
        vkEndCommandBuffer(cb_a2);
        assert_eq!(submit_cb(queue_a, cb_a2), 0);
        vkDeviceWaitIdle(dev_a);
        vkDestroyImage(dev_a, img_a, std::ptr::null());
        assert_eq!(submit_cb(queue_a, cb_a2), -4);
        vkDestroyPipeline(dev_a, pipe_a, std::ptr::null());
        assert_eq!(submit_cb(queue_a, cb_a2), -4);
        vkFreeMemory(dev_a, vmem_a, std::ptr::null());
        vkFreeMemory(dev_a, vmem_a2, std::ptr::null());
        assert_eq!(submit_cb(queue_a, cb_a2), -4);
    }

    // Independent dev_b continues working after dev_a is destroyed, and a fresh dev_c succeeds.
    let vs_b = make_shader_module(dev_b, &vs_spv);
    let fs_b = make_shader_module(dev_b, &fs_spv);
    let pipe_b = create_simple_gfx_pipeline(dev_b, 0, vs_b, fs_b);
    let (vbuf_b, _vmem_b, _) = create_mapped_vertex_buffer(
        dev_b,
        [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]],
    );
    let (_img_b, _imem_b, view_b) = create_8x8_color_target(dev_b);
    let (rp_b, fb_b) = create_simple_rp_and_fb(dev_b, view_b);
    let (_pool_b, cb_b) = alloc_cmdbuf(dev_b);
    unsafe {
        vkBeginCommandBuffer(cb_b, std::ptr::null());
        let mut rpb = [0u8; 64];
        rpb[0..4].copy_from_slice(&43u32.to_le_bytes());
        rpb[16..24].copy_from_slice(&rp_b.to_le_bytes());
        rpb[24..32].copy_from_slice(&fb_b.to_le_bytes());
        rpb[48..52].copy_from_slice(&1u32.to_le_bytes());
        vkCmdBeginRenderPass(cb_b, rpb.as_ptr() as *const _, 0);
        vkCmdBindPipeline(cb_b, 0, pipe_b);
        let vbufs = [vbuf_b];
        let voffs = [0u64];
        vkCmdBindVertexBuffers(cb_b, 0, 1, vbufs.as_ptr(), voffs.as_ptr());
        vkCmdDraw(cb_b, 3, 1, 0, 0);
        vkCmdEndRenderPass(cb_b);
        vkEndCommandBuffer(cb_b);

        vkDestroyDevice(dev_a, std::ptr::null());
        assert_eq!(submit_cb(queue_b, cb_b), 0);
        vkQueueWaitIdle(queue_b);
        vkDestroyDevice(dev_b, std::ptr::null());
    }

    let (dev_c, _queue_c) = create_device_and_queue(pd);
    assert!(!dev_c.is_null());
    unsafe {
        vkDestroyDevice(dev_c, std::ptr::null());
        vkDestroyInstance(instance, std::ptr::null());
    }
}
