//! In-process end-to-end Wave 5B ICD <-> aqueduct-gpu-host::Session wire gate.
//!
//! Exercises `atrium-vk-icd`'s C ABI (`vk_icdGetInstanceProcAddr` wrapped in
//! `ash::Entry::from_static_fn`) over a real Unix socket into
//! `aqueduct_gpu_host::Session` backed by a full-capability mock `Backend`,
//! validating:
//! - PhysicalDevice Properties2 / Features2 / FormatProperties / ImageFormatProperties
//! - Extended formats (`R8_UNORM`, `R8G8_UNORM`, `B8G8R8A8_SRGB`, `A2B10G10R10_UNORM_PACK32`,
//!   `D16_UNORM`, `D32_SFLOAT`)
//! - `vkCreateImage` / `vkGetImageMemoryRequirements` / `vkCreateImageView`
//!   (`Tex2D`, `Tex2DArray`, `Cube`, bounded mips/layers) -> `OP_GPU_IMAGE_VIEW_CREATE`
//!   and descriptor writes carrying `view_id`
//! - `vkCreateSampler` (`compare_enable`, `max_anisotropy`, anisotropy-disabled clamping)
//! - `vkCreateGraphicsPipelines` (`TriangleFan`, `PolygonMode::Line`, `A2B10G10R10_UNORM`
//!   vertex attribute, dynamic rendering `VkPipelineRenderingCreateInfo`, `PrimitiveId`,
//!   `ImageQuery`, `Cube`, `Dim2DArray` SPIR-V validation via `Session`)
//! - `vkCmdCopyBufferToImage2`, `vkCmdCopyImageToBuffer2`, `vkCmdBlitImage2`,
//!   `vkCmdBeginRendering`, `vkCmdClearAttachments`
//! - `vkCmdBuildAccelerationStructuresKHR` (`MODE_BUILD_KHR` + `MODE_UPDATE_KHR` refit
//!   `src == dst`), `vkGetRayTracingShaderGroupHandlesKHR`, `vkCmdTraceRaysKHR`

mod common;

use std::ffi::CStr;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::thread;

use aqueduct::Connection;
use aqueduct_gpu::backends::{BackendId, GpuVendor};
use aqueduct_gpu::frame::FrameDecoder;
use aqueduct_gpu::opcodes::FrameOp;
use aqueduct_gpu::payloads::{
    AsBuildSizesPayload, AsBuildSizesResponse, AsCreatePayload, HandshakeResponse,
    ImageCreatePayload, ImageViewCreatePayload, QueryPoolResultsResponse, QueryType,
    RtPipelineCreatePayload, SamplerCreatePayload,
};
use aqueduct_gpu::{
    BindDescriptorArrayCmd, BuildAccelerationStructuresCmd, CopyQueryPoolResultsCmd,
    DrawIndexedIndirectCountCmd, DrawIndirectCountCmd, EndQueryCmd, ResetQueryPoolCmd, ResourceId,
    Tier2PipelineStateBlob, Tier2PolygonMode, Tier2PrimitiveTopology, VertexFormat,
    WriteTimestampCmd,
};
use aqueduct_gpu_host::{Backend, Session};
use ash::khr::{acceleration_structure, push_descriptor, ray_tracing_pipeline};
use ash::vk;
use rspirv::binary::Assemble;
use rspirv::dr::{Builder, Operand};
use rspirv::spirv::{
    AddressingModel, BuiltIn, Capability, Decoration, Dim, ExecutionModel, FunctionControl,
    ImageFormat, MemoryModel, StorageClass,
};

#[derive(Default)]
struct RecordedOps {
    images: Vec<(ResourceId, ImageCreatePayload)>,
    destroyed_images: Vec<ResourceId>,
    image_views: Vec<ImageViewCreatePayload>,
    destroyed_views: Vec<ResourceId>,
    samplers: Vec<(ResourceId, SamplerCreatePayload)>,
    presents: Vec<(ResourceId, u64, u64)>,
    gfx_pipelines: Vec<(ResourceId, Tier2PipelineStateBlob)>,
    rt_pipelines: Vec<(ResourceId, usize)>,
    frame_ops: Vec<(FrameOp, Vec<u8>)>,
    as_created: Vec<AsCreatePayload>,
    query_pools: std::collections::HashMap<ResourceId, (QueryType, Vec<u64>, Vec<bool>)>,
    destroyed_query_pools: Vec<ResourceId>,
    reset_query_pools: Vec<(ResourceId, u32, u32)>,
}

struct MockFullRdna4Backend {
    ops: Arc<Mutex<RecordedOps>>,
    extra_caps: u64,
}

impl MockFullRdna4Backend {
    fn new(ops: Arc<Mutex<RecordedOps>>) -> Self {
        Self { ops, extra_caps: 0 }
    }

    fn new_with_caps(ops: Arc<Mutex<RecordedOps>>, extra_caps: u64) -> Self {
        Self { ops, extra_caps }
    }
}

impl Backend for MockFullRdna4Backend {
    fn identity(&self) -> BackendId {
        BackendId::new(GpuVendor::Amd, 0x4609)
    }

    fn caps(&self) -> u64 {
        HandshakeResponse::CAPS_FULL_GRAPHICS
            | HandshakeResponse::CAPS_CHECKED_COMPUTE
            | HandshakeResponse::CAPS_CHECKED_GRAPHICS
            | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
            | HandshakeResponse::CAPS_RAY_QUERY
            | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE
            | self.extra_caps
    }

    fn max_frame_bytes(&self) -> u32 {
        4 * 1024 * 1024
    }

    fn max_fences_inflight(&self) -> u32 {
        32
    }

    fn allocate_memory(&self, _size: u64, _usage: u8) -> [u8; 32] {
        [0x5B; 32]
    }

    fn image_create_full(
        &self,
        id: ResourceId,
        req: &ImageCreatePayload,
    ) -> Result<(), String> {
        self.ops.lock().unwrap().images.push((id, req.clone()));
        Ok(())
    }

    fn image_view_create(&self, req: &ImageViewCreatePayload) -> Result<(), String> {
        self.ops.lock().unwrap().image_views.push(req.clone());
        Ok(())
    }

    fn image_view_destroyed(&self, view_id: ResourceId) {
        self.ops.lock().unwrap().destroyed_views.push(view_id);
    }

    fn image_destroyed(&self, image_id: ResourceId) {
        self.ops.lock().unwrap().destroyed_images.push(image_id);
    }

    fn present(&self, image_id: ResourceId, surface_id: u64, frame_id: u64) {
        self.ops.lock().unwrap().presents.push((image_id, surface_id, frame_id));
    }

    fn sampler_create_checked(
        &self,
        id: ResourceId,
        req: &SamplerCreatePayload,
    ) -> Result<(), String> {
        self.ops.lock().unwrap().samplers.push((id, req.clone()));
        Ok(())
    }

    fn register_graphics_pipeline(
        &self,
        id: ResourceId,
        _vs: &[u8],
        _fs: &[u8],
        state: &Tier2PipelineStateBlob,
    ) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .gfx_pipelines
            .push((id, state.clone()));
        Ok(())
    }

    fn buffer_device_address(&self, buffer_id: ResourceId) -> Result<u64, String> {
        Ok(0x0000_DEAD_0000_0000 + u64::from(buffer_id.local_id()) * 0x10000)
    }

    fn as_build_sizes(&self, _req: &AsBuildSizesPayload) -> Result<AsBuildSizesResponse, String> {
        Ok(AsBuildSizesResponse {
            acceleration_structure_size: 8192,
            update_scratch_size: 2048,
            build_scratch_size: 4096,
        })
    }

    fn as_create(&self, req: &AsCreatePayload) -> Result<u64, String> {
        let va = 0x0000_BEEF_0000_0000 + u64::from(req.as_id.local_id()) * 0x10000;
        self.ops.lock().unwrap().as_created.push(req.clone());
        Ok(va)
    }

    fn rt_pipeline_create(
        &self,
        req: &RtPipelineCreatePayload,
        stage_spirvs: &[Vec<u8>],
    ) -> Result<(), String> {
        self.ops
            .lock()
            .unwrap()
            .rt_pipelines
            .push((req.pipeline_id, stage_spirvs.len()));
        Ok(())
    }

    fn rt_shader_group_handles(
        &self,
        _pipeline_id: ResourceId,
        first_group: u32,
        group_count: u32,
    ) -> Result<(Vec<u8>, u32), String> {
        let mut out = Vec::with_capacity(group_count as usize * 32);
        for g in 0..group_count {
            let mut h = [0u8; 32];
            h[0..4].copy_from_slice(&(first_group + g).to_le_bytes());
            out.extend_from_slice(&h);
        }
        Ok((out, 32))
    }

    fn create_query_pool(
        &self,
        pool_id: ResourceId,
        query_type: QueryType,
        query_count: u32,
    ) -> Result<(), String> {
        let mut ops = self.ops.lock().unwrap();
        ops.query_pools.insert(
            pool_id,
            (
                query_type,
                vec![0u64; query_count as usize],
                vec![false; query_count as usize],
            ),
        );
        Ok(())
    }

    fn destroy_query_pool(&self, pool_id: ResourceId) {
        let mut ops = self.ops.lock().unwrap();
        ops.query_pools.remove(&pool_id);
        ops.destroyed_query_pools.push(pool_id);
    }

    fn reset_query_pool(
        &self,
        pool_id: ResourceId,
        first_query: u32,
        query_count: u32,
    ) -> Result<(), String> {
        let mut ops = self.ops.lock().unwrap();
        ops.reset_query_pools
            .push((pool_id, first_query, query_count));
        let (_, vals, written) = ops
            .query_pools
            .get_mut(&pool_id)
            .ok_or("unknown mock query pool")?;
        for q in first_query as usize..(first_query + query_count) as usize {
            vals[q] = 0;
            written[q] = false;
        }
        Ok(())
    }

    fn get_query_pool_results(
        &self,
        pool_id: ResourceId,
        first_query: u32,
        query_count: u32,
        _flags: u32,
    ) -> Result<QueryPoolResultsResponse, String> {
        let ops = self.ops.lock().unwrap();
        let (_, vals, written) = ops
            .query_pools
            .get(&pool_id)
            .ok_or("unknown mock query pool")?;
        let start = first_query as usize;
        let end = start + query_count as usize;
        let mut ready = true;
        let mut out_vals = Vec::with_capacity(query_count as usize);
        let mut out_avail = Vec::with_capacity(query_count as usize);
        for q in start..end {
            if written[q] {
                out_vals.push(vals[q]);
                out_avail.push(1);
            } else {
                ready = false;
                out_vals.push(0);
                out_avail.push(0);
            }
        }
        Ok(QueryPoolResultsResponse {
            ready,
            values: out_vals,
            availability: out_avail,
        })
    }

    fn submit_frame(&self, _fence_id: ResourceId, _timeline: u64, frame_buf: &[u8]) -> bool {
        let mut dec = FrameDecoder::new(frame_buf);
        let mut guard = self.ops.lock().unwrap();
        while let Ok(Some((op, body))) = dec.next() {
            match op {
                FrameOp::ResetQueryPool => {
                    if let Ok(cmd) = ResetQueryPoolCmd::from_bytes(body) {
                        if let Some((_, vals, written)) =
                            guard.query_pools.get_mut(&ResourceId(cmd.pool_id))
                        {
                            for q in cmd.first_query as usize
                                ..(cmd.first_query + cmd.query_count) as usize
                            {
                                if q < vals.len() {
                                    vals[q] = 0;
                                    written[q] = false;
                                }
                            }
                        }
                    }
                }
                FrameOp::WriteTimestamp => {
                    if let Ok(cmd) = WriteTimestampCmd::from_bytes(body) {
                        if let Some((QueryType::Timestamp, vals, written)) =
                            guard.query_pools.get_mut(&ResourceId(cmd.pool_id))
                        {
                            let idx = cmd.query as usize;
                            if idx < vals.len() {
                                vals[idx] = 1000 + u64::from(cmd.query) * 500;
                                written[idx] = true;
                            }
                        }
                    }
                }
                FrameOp::EndQuery => {
                    if let Ok(cmd) = EndQueryCmd::from_bytes(body) {
                        if let Some((QueryType::Occlusion, vals, written)) =
                            guard.query_pools.get_mut(&ResourceId(cmd.pool_id))
                        {
                            let idx = cmd.query as usize;
                            if idx < vals.len() {
                                vals[idx] = 42;
                                written[idx] = true;
                            }
                        }
                    }
                }
                _ => {}
            }
            guard.frame_ops.push((op, body.to_vec()));
        }
        true
    }
}

fn assemble(b: Builder) -> Vec<u32> {
    b.module().assemble()
}

fn spv_vs_pos_col() -> Vec<u32> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let p_in_v3 = b.type_pointer(None, StorageClass::Input, v3f);
    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let in_pos = b.variable(p_in_v3, None, StorageClass::Input, None);
    let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
    let out_pos = b.variable(p_out_v4, None, StorageClass::Output, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);
    b.decorate(in_pos, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(out_pos, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::Position)]);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let p3 = b.load(v3f, None, in_pos, None, []).unwrap();
    let c0 = b.composite_extract(f32_t, None, p3, [0]).unwrap();
    let c1 = b.composite_extract(f32_t, None, p3, [1]).unwrap();
    let c2 = b.composite_extract(f32_t, None, p3, [2]).unwrap();
    let p4 = b.composite_construct(v4f, None, [c0, c1, c2, cf1]).unwrap();
    let col = b.load(v4f, None, in_col, None, []).unwrap();
    b.store(out_pos, p4, None, []).unwrap();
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

fn spv_fs_prim_id_array_cube_query_dref() -> Vec<u32> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::ImageQuery);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let i32_t = b.type_int(32, 1);
    let v2f = b.type_vector(f32_t, 2);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let v2i = b.type_vector(i32_t, 2);
    let v3i = b.type_vector(i32_t, 3);

    let img_dref = b.type_image(f32_t, Dim::Dim2D, 1, 0, 0, 1, ImageFormat::Unknown, None);
    let simg_dref = b.type_sampled_image(img_dref);
    let img_arr = b.type_image(f32_t, Dim::Dim2D, 0, 1, 0, 1, ImageFormat::Unknown, None);
    let simg_arr = b.type_sampled_image(img_arr);
    let img_cube = b.type_image(f32_t, Dim::DimCube, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let simg_cube = b.type_sampled_image(img_cube);

    let p_sdref = b.type_pointer(None, StorageClass::UniformConstant, simg_dref);
    let p_sarr = b.type_pointer(None, StorageClass::UniformConstant, simg_arr);
    let p_scube = b.type_pointer(None, StorageClass::UniformConstant, simg_cube);
    let p_in_v4 = b.type_pointer(None, StorageClass::Input, v4f);
    let p_in_i32 = b.type_pointer(None, StorageClass::Input, i32_t);
    let p_out_v4 = b.type_pointer(None, StorageClass::Output, v4f);

    let u_dref = b.variable(p_sdref, None, StorageClass::UniformConstant, None);
    let u_arr = b.variable(p_sarr, None, StorageClass::UniformConstant, None);
    let u_cube = b.variable(p_scube, None, StorageClass::UniformConstant, None);
    let in_col = b.variable(p_in_v4, None, StorageClass::Input, None);
    let in_prim = b.variable(p_in_i32, None, StorageClass::Input, None);
    let out_col = b.variable(p_out_v4, None, StorageClass::Output, None);

    b.decorate(u_dref, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(u_dref, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(u_arr, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(u_arr, Decoration::Binding, [Operand::LiteralBit32(1)]);
    b.decorate(u_cube, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(u_cube, Decoration::Binding, [Operand::LiteralBit32(2)]);
    b.decorate(in_col, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(in_prim, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::PrimitiveId)]);
    b.decorate(in_prim, Decoration::Flat, []);
    b.decorate(out_col, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0i = b.constant_bit32(i32_t, 0);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf05 = b.constant_bit32(f32_t, 0.5f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let uv2 = b.constant_composite(v2f, [cf05, cf05]);
    let uv3 = b.constant_composite(v3f, [cf05, cf05, cf1]);
    let cdir = b.constant_composite(v3f, [cf1, cf0, cf0]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let sd = b.load(simg_dref, None, u_dref, None, []).unwrap();
    let sa = b.load(simg_arr, None, u_arr, None, []).unwrap();
    let sc = b.load(simg_cube, None, u_cube, None, []).unwrap();

    let ia = b.image(img_arr, None, sa).unwrap();
    let sz_arr = b.image_query_size_lod(v3i, None, ia, c0i).unwrap();
    let ic = b.image(img_cube, None, sc).unwrap();
    let sz_cube = b.image_query_size_lod(v2i, None, ic, c0i).unwrap();
    let w_a = b.composite_extract(i32_t, None, sz_arr, [0]).unwrap();
    let w_c = b.composite_extract(i32_t, None, sz_cube, [0]).unwrap();
    let pid = b.load(i32_t, None, in_prim, None, []).unwrap();
    let sum_i = b.i_add(i32_t, None, w_a, w_c).unwrap();
    let sum_p = b.i_add(i32_t, None, sum_i, pid).unwrap();
    let _sum_f = b.convert_s_to_f(f32_t, None, sum_p).unwrap();

    let dref = b.image_sample_dref_explicit_lod(
        f32_t,
        None,
        sd,
        uv2,
        cf05,
        rspirv::spirv::ImageOperands::LOD,
        [Operand::IdRef(cf0)],
    ).unwrap();
    let a_s = b.image_sample_explicit_lod(
        v4f,
        None,
        sa,
        uv3,
        rspirv::spirv::ImageOperands::LOD,
        [Operand::IdRef(cf0)],
    ).unwrap();
    let c_s = b.image_sample_explicit_lod(
        v4f,
        None,
        sc,
        cdir,
        rspirv::spirv::ImageOperands::LOD,
        [Operand::IdRef(cf0)],
    ).unwrap();
    let vcol = b.load(v4f, None, in_col, None, []).unwrap();
    let a0 = b.composite_extract(f32_t, None, a_s, [0]).unwrap();
    let c0 = b.composite_extract(f32_t, None, c_s, [0]).unwrap();
    let v3 = b.composite_extract(f32_t, None, vcol, [3]).unwrap();
    let res = b.composite_construct(v4f, None, [dref, a0, c0, v3]).unwrap();
    b.store(out_col, res, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(
        ExecutionModel::Fragment,
        m,
        "main",
        [in_col, in_prim, out_col],
    );
    b.execution_mode(m, rspirv::spirv::ExecutionMode::OriginUpperLeft, []);
    assemble(b)
}

fn spv_rt_raygen() -> Vec<u32> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.extension("SPV_KHR_ray_tracing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_pay = b.type_pointer(None, StorageClass::RayPayloadKHR, v4f);
    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_pay = b.variable(p_pay, None, StorageClass::RayPayloadKHR, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_pay, Decoration::Location, [Operand::LiteralBit32(0)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let cf01 = b.constant_bit32(f32_t, 0.01f32.to_bits());
    let c10 = b.constant_bit32(f32_t, 10.0f32.to_bits());
    let orig = b.constant_composite(v3f, [cf0, cf0, cf0]);
    let dir = b.constant_composite(v3f, [cf0, cf0, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    b.trace_ray_khr(accel, c0, cmask, c0, c0, c0, orig, cf01, dir, c10, v_pay)
        .unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::RayGenerationKHR, m, "main", [v_pay]);
    assemble(b)
}

fn spv_rt_chit_multi_bounce() -> Vec<u32> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.extension("SPV_KHR_ray_tracing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let u32_t = b.type_int(32, 0);
    let f32_t = b.type_float(32, None);
    let v3f = b.type_vector(f32_t, 3);
    let v4f = b.type_vector(f32_t, 4);
    let as_t = b.type_acceleration_structure_khr();

    let p_as = b.type_pointer(None, StorageClass::UniformConstant, as_t);
    let p_inc = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let p_sh = b.type_pointer(None, StorageClass::RayPayloadKHR, f32_t);
    let p_ht = b.type_pointer(None, StorageClass::Input, f32_t);

    let v_as = b.variable(p_as, None, StorageClass::UniformConstant, None);
    let v_inc = b.variable(p_inc, None, StorageClass::IncomingRayPayloadKHR, None);
    let v_sh = b.variable(p_sh, None, StorageClass::RayPayloadKHR, None);
    let v_ht = b.variable(p_ht, None, StorageClass::Input, None);
    b.decorate(v_as, Decoration::DescriptorSet, [Operand::LiteralBit32(0)]);
    b.decorate(v_as, Decoration::Binding, [Operand::LiteralBit32(0)]);
    b.decorate(v_inc, Decoration::Location, [Operand::LiteralBit32(0)]);
    b.decorate(v_sh, Decoration::Location, [Operand::LiteralBit32(1)]);
    b.decorate(v_ht, Decoration::BuiltIn, [Operand::BuiltIn(BuiltIn::RayTmaxKHR)]);

    let c0 = b.constant_bit32(u32_t, 0);
    let c1 = b.constant_bit32(u32_t, 1);
    let cflags = b.constant_bit32(u32_t, 4 | 8);
    let cmask = b.constant_bit32(u32_t, 0xff);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf01 = b.constant_bit32(f32_t, 0.01f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let c10 = b.constant_bit32(f32_t, 10.0f32.to_bits());
    let orig = b.constant_composite(v3f, [cf0, cf0, cf0]);
    let dir = b.constant_composite(v3f, [cf1, cf0, cf0]);
    let col = b.constant_composite(v4f, [cf0, cf1, cf0, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    let _ht = b.load(f32_t, None, v_ht, None, []).unwrap();
    let accel = b.load(as_t, None, v_as, None, []).unwrap();
    b.store(v_sh, cf0, None, []).unwrap();
    b.trace_ray_khr(accel, cflags, cmask, c0, c0, c1, orig, cf01, dir, c10, v_sh)
        .unwrap();
    let _shv = b.load(f32_t, None, v_sh, None, []).unwrap();
    b.store(v_inc, col, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::ClosestHitKHR, m, "main", [v_inc, v_sh, v_ht]);
    assemble(b)
}

fn spv_rt_miss() -> Vec<u32> {
    let mut b = Builder::new();
    b.capability(Capability::Shader);
    b.capability(Capability::RayTracingKHR);
    b.extension("SPV_KHR_ray_tracing");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_t = b.type_float(32, None);
    let v4f = b.type_vector(f32_t, 4);
    let p_inc = b.type_pointer(None, StorageClass::IncomingRayPayloadKHR, v4f);
    let v_inc = b.variable(p_inc, None, StorageClass::IncomingRayPayloadKHR, None);
    b.decorate(v_inc, Decoration::Location, [Operand::LiteralBit32(0)]);
    let cf0 = b.constant_bit32(f32_t, 0.0f32.to_bits());
    let cf1 = b.constant_bit32(f32_t, 1.0f32.to_bits());
    let bg = b.constant_composite(v4f, [cf0, cf0, cf1, cf1]);

    let fn_t = b.type_function(void, []);
    let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
    b.begin_block(None).unwrap();
    b.store(v_inc, bg, None, []).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::MissKHR, m, "main", [v_inc]);
    assemble(b)
}

unsafe extern "system" fn icd_get_instance_proc_addr(
    instance: vk::Instance,
    p_name: *const std::os::raw::c_char,
) -> vk::PFN_vkVoidFunction {
    use ash::vk::Handle;
    let raw = atrium_vk_icd::vk_icdGetInstanceProcAddr(
        instance.as_raw() as *mut std::ffi::c_void,
        p_name,
    );
    std::mem::transmute(raw)
}

#[test]
fn rdna4_wave5b_icd_to_session_wire_roundtrip() {
    let sock = common::tmp_socket("rdna4-wave5b-wire");
    let _ = std::fs::remove_file(&sock);
    let _env_guard = common::EnvLock::set(&sock);

    let listener = UnixListener::bind(&sock).expect("bind test unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend = Arc::new(MockFullRdna4Backend::new(Arc::clone(&ops)));

    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept ICD socket");
        let conn = Connection::wrap(stream).expect("wrap Connection");
        Session::new(conn, backend).run()
    });

    let static_fn = ash::StaticFn {
        get_instance_proc_addr: icd_get_instance_proc_addr,
    };
    // SAFETY: `static_fn` delegates directly to `atrium_vk_icd::vk_icdGetInstanceProcAddr`.
    let entry = unsafe { ash::Entry::from_static_fn(static_fn) };

    let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
    let inst_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
    let instance = unsafe { entry.create_instance(&inst_ci, None) }.expect("vkCreateInstance");

    let phys_list = unsafe { instance.enumerate_physical_devices() }.expect("enumerate phys");
    assert_eq!(phys_list.len(), 1);
    let phys = phys_list[0];

    // 1. PhysicalDevice Properties2 / Features2 / FormatProperties / ImageFormatProperties
    let mut rt_props = vk::PhysicalDeviceRayTracingPipelinePropertiesKHR::default();
    let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut rt_props);
    unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
    assert!(props2.properties.limits.max_sampler_anisotropy >= 16.0);
    assert_eq!(rt_props.max_ray_recursion_depth, 2);
    assert_eq!(rt_props.shader_group_handle_size, 32);

    let mut v13_feats = vk::PhysicalDeviceVulkan13Features::default();
    let mut bda_feats = vk::PhysicalDeviceBufferDeviceAddressFeatures::default();
    let mut as_feats = vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default();
    let mut rt_feats = vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default();
    let mut rq_feats = vk::PhysicalDeviceRayQueryFeaturesKHR::default();
    let mut feats2 = vk::PhysicalDeviceFeatures2::default()
        .push_next(&mut v13_feats)
        .push_next(&mut bda_feats)
        .push_next(&mut as_feats)
        .push_next(&mut rt_feats)
        .push_next(&mut rq_feats);
    unsafe { instance.get_physical_device_features2(phys, &mut feats2) };
    assert_eq!(feats2.features.sampler_anisotropy, vk::TRUE);
    assert_eq!(feats2.features.fill_mode_non_solid, vk::TRUE);
    assert_eq!(v13_feats.dynamic_rendering, vk::TRUE);
    assert_eq!(v13_feats.synchronization2, vk::TRUE);
    assert_eq!(bda_feats.buffer_device_address, vk::TRUE);
    assert_eq!(as_feats.acceleration_structure, vk::TRUE);
    assert_eq!(rt_feats.ray_tracing_pipeline, vk::TRUE);
    assert_eq!(rq_feats.ray_query, vk::TRUE);

    for fmt in [
        vk::Format::R8_UNORM,
        vk::Format::R8G8_UNORM,
        vk::Format::B8G8R8A8_SRGB,
        vk::Format::A2B10G10R10_UNORM_PACK32,
        vk::Format::D16_UNORM,
        vk::Format::D32_SFLOAT,
    ] {
        let fp = unsafe { instance.get_physical_device_format_properties(phys, fmt) };
        assert!(
            fp.optimal_tiling_features
                .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE),
            "format {fmt:?} missing SAMPLED_IMAGE"
        );
    }

    let cube_props = unsafe {
        instance.get_physical_device_image_format_properties(
            phys,
            vk::Format::R8_UNORM,
            vk::ImageType::TYPE_2D,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            vk::ImageCreateFlags::CUBE_COMPATIBLE,
        )
    }
    .expect("cube image format props");
    assert_eq!(cube_props.max_mip_levels, 14);
    assert_eq!(cube_props.max_array_layers, 256);

    // 2. CreateDevice negotiating Vulkan 1.3 + RT + PushDescriptor + BDA extensions
    let exts = [
        ash::khr::buffer_device_address::NAME.as_ptr(),
        ash::khr::acceleration_structure::NAME.as_ptr(),
        ash::khr::ray_tracing_pipeline::NAME.as_ptr(),
        ash::khr::ray_query::NAME.as_ptr(),
        ash::khr::push_descriptor::NAME.as_ptr(),
        ash::khr::dynamic_rendering::NAME.as_ptr(),
    ];
    let q_prio = [1.0f32];
    let q_ci = [vk::DeviceQueueCreateInfo::default()
        .queue_family_index(0)
        .queue_priorities(&q_prio)];
    let mut en_v13 = vk::PhysicalDeviceVulkan13Features::default()
        .dynamic_rendering(true)
        .synchronization2(true);
    let mut en_bda =
        vk::PhysicalDeviceBufferDeviceAddressFeatures::default().buffer_device_address(true);
    let mut en_as =
        vk::PhysicalDeviceAccelerationStructureFeaturesKHR::default().acceleration_structure(true);
    let mut en_rt =
        vk::PhysicalDeviceRayTracingPipelineFeaturesKHR::default().ray_tracing_pipeline(true);
    let mut en_rq = vk::PhysicalDeviceRayQueryFeaturesKHR::default().ray_query(true);
    let en_feats = vk::PhysicalDeviceFeatures::default()
        .sampler_anisotropy(true)
        .fill_mode_non_solid(true)
        .image_cube_array(true);
    let dev_ci = vk::DeviceCreateInfo::default()
        .queue_create_infos(&q_ci)
        .enabled_extension_names(&exts)
        .enabled_features(&en_feats)
        .push_next(&mut en_v13)
        .push_next(&mut en_bda)
        .push_next(&mut en_as)
        .push_next(&mut en_rt)
        .push_next(&mut en_rq);
    let device = unsafe { instance.create_device(phys, &dev_ci, None) }.expect("create_device");
    let queue = unsafe { device.get_device_queue(0, 0) };
    let accel_ext = acceleration_structure::Device::new(&instance, &device);
    let rt_ext = ray_tracing_pipeline::Device::new(&instance, &device);
    let push_desc_ext = push_descriptor::Device::new(&instance, &device);

    // 3. Images + ImageViews (Tex2D depth, Tex2DArray, Cube) + Samplers
    let mem = unsafe {
        device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(4 * 1024 * 1024)
                .memory_type_index(0),
            None,
        )
    }
    .expect("allocate_memory");

    let alloc_img_mem = |img: vk::Image| -> vk::DeviceMemory {
        let req = unsafe { device.get_image_memory_requirements(img) };
        let m = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size.max(4096))
                    .memory_type_index(0),
                None,
            )
        }
        .expect("allocate_memory(img)");
        unsafe { device.bind_image_memory(img, m, 0) }.unwrap();
        m
    };

    let img_depth = unsafe {
        device.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::D32_SFLOAT)
                .extent(vk::Extent3D { width: 64, height: 64, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT | vk::ImageUsageFlags::SAMPLED),
            None,
        )
    }
    .expect("create depth img");
    let depth_req = unsafe { device.get_image_memory_requirements(img_depth) };
    assert_eq!(depth_req.size, 65_536);
    assert_eq!(depth_req.alignment, 65_536);
    let _mem_depth = alloc_img_mem(img_depth);
    let view_depth = unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img_depth)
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
    }
    .expect("view depth");

    let img_arr = unsafe {
        device.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R8G8_UNORM)
                .extent(vk::Extent3D { width: 128, height: 64, depth: 1 })
                .mip_levels(3)
                .array_layers(4)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
            None,
        )
    }
    .expect("create array img");
    let _mem_arr = alloc_img_mem(img_arr);
    let view_arr = unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img_arr)
                .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                .format(vk::Format::R8G8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 1,
                    level_count: 2,
                    base_array_layer: 1,
                    layer_count: 3,
                }),
            None,
        )
    }
    .expect("view array");

    let img_cube = unsafe {
        device.create_image(
            &vk::ImageCreateInfo::default()
                .flags(vk::ImageCreateFlags::CUBE_COMPATIBLE)
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::R8_UNORM)
                .extent(vk::Extent3D { width: 64, height: 64, depth: 1 })
                .mip_levels(2)
                .array_layers(6)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
            None,
        )
    }
    .expect("create cube img");
    let _mem_cube = alloc_img_mem(img_cube);
    let view_cube = unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img_cube)
                .view_type(vk::ImageViewType::CUBE)
                .format(vk::Format::R8_UNORM)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 2,
                    base_array_layer: 0,
                    layer_count: 6,
                }),
            None,
        )
    }
    .expect("view cube");

    let img_mrt = unsafe {
        device.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_SRGB)
                .extent(vk::Extent3D { width: 64, height: 64, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST),
            None,
        )
    }
    .expect("create srgb color img");
    let _mem_mrt = alloc_img_mem(img_mrt);
    let view_mrt = unsafe {
        device.create_image_view(
            &vk::ImageViewCreateInfo::default()
                .image(img_mrt)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_SRGB)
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
    .expect("view mrt");

    let samp_cmp = unsafe {
        device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .mag_filter(vk::Filter::LINEAR)
                .min_filter(vk::Filter::LINEAR)
                .compare_enable(true)
                .compare_op(vk::CompareOp::LESS_OR_EQUAL)
                .anisotropy_enable(true)
                .max_anisotropy(8.0),
            None,
        )
    }
    .expect("sampler cmp");
    let samp_no_aniso = unsafe {
        device.create_sampler(
            &vk::SamplerCreateInfo::default()
                .anisotropy_enable(false)
                .max_anisotropy(16.0),
            None,
        )
    }
    .expect("sampler no_aniso");

    // 4. Shaders & GraphicsPipeline (TriangleFan, PolygonMode::LINE, A2B10G10R10, DynamicRendering)
    let vs_code = spv_vs_pos_col();
    let fs_code = spv_fs_prim_id_array_cube_query_dref();
    let vs_mod = unsafe {
        device.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&vs_code),
            None,
        )
    }
    .expect("vs module");
    let fs_mod = unsafe {
        device.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&fs_code),
            None,
        )
    }
    .expect("fs module");

    let dsl_bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let dsl = unsafe {
        device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&dsl_bindings),
            None,
        )
    }
    .unwrap();
    let pipe_layout = unsafe {
        device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
            None,
        )
    }
    .unwrap();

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
        .topology(vk::PrimitiveTopology::TRIANGLE_FAN)
        .primitive_restart_enable(true);
    let vp_st = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rast = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::LINE)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let msaa = vk::PipelineMultisampleStateCreateInfo::default()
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
    let color_fmts = [vk::Format::B8G8R8A8_SRGB];
    let mut dyn_rend_ci = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&color_fmts)
        .depth_attachment_format(vk::Format::D32_SFLOAT);
    let main_name = CStr::from_bytes_with_nul(b"main\0").unwrap();
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs_mod)
            .name(main_name),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs_mod)
            .name(main_name),
    ];
    let gp_ci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp_st)
        .rasterization_state(&rast)
        .multisample_state(&msaa)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb_st)
        .dynamic_state(&dyn_st)
        .layout(pipe_layout)
        .push_next(&mut dyn_rend_ci);
    let gfx_pipe = unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None) }
        .expect("create_graphics_pipelines")[0];

    // 5. Buffers, AccelerationStructure (BUILD + UPDATE), RT pipeline + SBT handles
    let buf = unsafe {
        device.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(65536)
                .usage(
                    vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                        | vk::BufferUsageFlags::TRANSFER_SRC
                        | vk::BufferUsageFlags::TRANSFER_DST
                        | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY_KHR
                        | vk::BufferUsageFlags::ACCELERATION_STRUCTURE_STORAGE_KHR
                        | vk::BufferUsageFlags::SHADER_BINDING_TABLE_KHR,
                ),
            None,
        )
    }
    .unwrap();
    unsafe { device.bind_buffer_memory(buf, mem, 0) }.unwrap();
    let buf_va = unsafe {
        device.get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buf))
    };
    assert_ne!(buf_va, 0);

    let as_obj = unsafe {
        accel_ext.create_acceleration_structure(
            &vk::AccelerationStructureCreateInfoKHR::default()
                .buffer(buf)
                .size(8192)
                .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL),
            None,
        )
    }
    .expect("create_as");

    let rg_mod = unsafe {
        device.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&spv_rt_raygen()),
            None,
        )
    }
    .unwrap();
    let ch_mod = unsafe {
        device.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&spv_rt_chit_multi_bounce()),
            None,
        )
    }
    .unwrap();
    let ms_mod = unsafe {
        device.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&spv_rt_miss()),
            None,
        )
    }
    .unwrap();
    let rt_dsl_b = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::ACCELERATION_STRUCTURE_KHR)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::RAYGEN_KHR | vk::ShaderStageFlags::CLOSEST_HIT_KHR)];
    let rt_dsl = unsafe {
        device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default()
                .flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR)
                .bindings(&rt_dsl_b),
            None,
        )
    }
    .unwrap();
    let rt_layout = unsafe {
        device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[rt_dsl]),
            None,
        )
    }
    .unwrap();
    let rt_stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::RAYGEN_KHR)
            .module(rg_mod)
            .name(main_name),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::CLOSEST_HIT_KHR)
            .module(ch_mod)
            .name(main_name),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::MISS_KHR)
            .module(ms_mod)
            .name(main_name),
    ];
    let rt_groups = [
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(0)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::TRIANGLES_HIT_GROUP)
            .general_shader(vk::SHADER_UNUSED_KHR)
            .closest_hit_shader(1)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
        vk::RayTracingShaderGroupCreateInfoKHR::default()
            .ty(vk::RayTracingShaderGroupTypeKHR::GENERAL)
            .general_shader(2)
            .closest_hit_shader(vk::SHADER_UNUSED_KHR)
            .any_hit_shader(vk::SHADER_UNUSED_KHR)
            .intersection_shader(vk::SHADER_UNUSED_KHR),
    ];
    let rt_ci = vk::RayTracingPipelineCreateInfoKHR::default()
        .stages(&rt_stages)
        .groups(&rt_groups)
        .max_pipeline_ray_recursion_depth(2)
        .layout(rt_layout);
    let rt_pipe = unsafe {
        rt_ext.create_ray_tracing_pipelines(
            vk::DeferredOperationKHR::null(),
            vk::PipelineCache::null(),
            &[rt_ci],
            None,
        )
    }
    .expect("create_rt_pipelines")[0];
    let handles = unsafe { rt_ext.get_ray_tracing_shader_group_handles(rt_pipe, 0, 3, 96) }
        .expect("get_handles");
    assert_eq!(handles.len(), 96);

    // 6. Command buffer recording: CopyBufToImg2, CopyImgToBuf2, Blit2, BeginRendering + ClearAttachments + PushDescriptorSet, AS Build + Update, TraceRays
    let pool = unsafe {
        device.create_command_pool(&vk::CommandPoolCreateInfo::default(), None)
    }
    .unwrap();
    let cb = unsafe {
        device.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )
    }
    .unwrap()[0];
    unsafe {
        device.begin_command_buffer(
            cb,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )
    }
    .unwrap();

    let reg_b2i = [vk::BufferImageCopy2::default()
        .image_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 1,
            base_array_layer: 2,
            layer_count: 1,
        })
        .image_extent(vk::Extent3D { width: 64, height: 32, depth: 1 })];
    unsafe {
        device.cmd_copy_buffer_to_image2(
            cb,
            &vk::CopyBufferToImageInfo2::default()
                .src_buffer(buf)
                .dst_image(img_arr)
                .regions(&reg_b2i),
        );
    }

    let reg_i2b = [vk::BufferImageCopy2::default()
        .image_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        })
        .image_extent(vk::Extent3D { width: 64, height: 64, depth: 1 })];
    unsafe {
        device.cmd_copy_image_to_buffer2(
            cb,
            &vk::CopyImageToBufferInfo2::default()
                .src_image(img_mrt)
                .dst_buffer(buf)
                .regions(&reg_i2b),
        );
    }

    let blit_reg = [vk::ImageBlit2::default()
        .src_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_offsets([
            vk::Offset3D { x: 0, y: 0, z: 0 },
            vk::Offset3D { x: 64, y: 64, z: 1 },
        ])
        .dst_subresource(vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .dst_offsets([
            vk::Offset3D { x: 0, y: 0, z: 0 },
            vk::Offset3D { x: 32, y: 32, z: 1 },
        ])];
    unsafe {
        device.cmd_blit_image2(
            cb,
            &vk::BlitImageInfo2::default()
                .src_image(img_mrt)
                .dst_image(img_cube)
                .regions(&blit_reg)
                .filter(vk::Filter::LINEAR),
        );
    }

    let col_att = [vk::RenderingAttachmentInfo::default()
        .image_view(view_mrt)
        .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)];
    let dep_att = vk::RenderingAttachmentInfo::default()
        .image_view(view_depth)
        .image_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE);
    let rend_info = vk::RenderingInfo::default()
        .render_area(vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D { width: 64, height: 64 },
        })
        .layer_count(1)
        .color_attachments(&col_att)
        .depth_attachment(&dep_att);
    unsafe {
        device.cmd_begin_rendering(cb, &rend_info);
        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, gfx_pipe);
        let img_infos = [
            vk::DescriptorImageInfo::default()
                .sampler(samp_cmp)
                .image_view(view_depth)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
            vk::DescriptorImageInfo::default()
                .sampler(samp_no_aniso)
                .image_view(view_arr)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
            vk::DescriptorImageInfo::default()
                .sampler(samp_no_aniso)
                .image_view(view_cube)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
        ];
        let push_w = [
            vk::WriteDescriptorSet::default()
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_infos[0..1]),
            vk::WriteDescriptorSet::default()
                .dst_binding(1)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_infos[1..2]),
            vk::WriteDescriptorSet::default()
                .dst_binding(2)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&img_infos[2..3]),
        ];
        push_desc_ext.cmd_push_descriptor_set(
            cb,
            vk::PipelineBindPoint::GRAPHICS,
            pipe_layout,
            0,
            &push_w,
        );
        device.cmd_clear_attachments(
            cb,
            &[vk::ClearAttachment::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .color_attachment(0)],
            &[vk::ClearRect::default()
                .rect(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 16, height: 16 },
                })
                .layer_count(1)],
        );
        device.cmd_end_rendering(cb);

        // Depth-only dynamic rendering pass must emit 44B BeginRenderPass with renderArea.
        let depth_only_info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D { width: 64, height: 64 },
            })
            .layer_count(1)
            .depth_attachment(&dep_att);
        device.cmd_begin_rendering(cb, &depth_only_info);
        device.cmd_end_rendering(cb);
    }

    let inst_geom = vk::AccelerationStructureGeometryKHR::default()
        .geometry_type(vk::GeometryTypeKHR::INSTANCES)
        .geometry(vk::AccelerationStructureGeometryDataKHR {
            instances: vk::AccelerationStructureGeometryInstancesDataKHR::default()
                .data(vk::DeviceOrHostAddressConstKHR { device_address: buf_va }),
        });
    let ranges = [vk::AccelerationStructureBuildRangeInfoKHR {
        primitive_count: 1,
        ..Default::default()
    }];
    let as_build = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
        .flags(vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE)
        .mode(vk::BuildAccelerationStructureModeKHR::BUILD)
        .dst_acceleration_structure(as_obj)
        .geometries(std::slice::from_ref(&inst_geom))
        .scratch_data(vk::DeviceOrHostAddressKHR { device_address: buf_va });
    let as_update = vk::AccelerationStructureBuildGeometryInfoKHR::default()
        .ty(vk::AccelerationStructureTypeKHR::TOP_LEVEL)
        .flags(vk::BuildAccelerationStructureFlagsKHR::ALLOW_UPDATE)
        .mode(vk::BuildAccelerationStructureModeKHR::UPDATE)
        .src_acceleration_structure(as_obj)
        .dst_acceleration_structure(as_obj)
        .geometries(std::slice::from_ref(&inst_geom))
        .scratch_data(vk::DeviceOrHostAddressKHR { device_address: buf_va });
    unsafe {
        accel_ext.cmd_build_acceleration_structures(cb, &[as_build, as_update], &[&ranges, &ranges]);
    }

    let sbt = vk::StridedDeviceAddressRegionKHR::default()
        .device_address(buf_va)
        .stride(32)
        .size(32);
    unsafe {
        device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::RAY_TRACING_KHR, rt_pipe);
        rt_ext.cmd_trace_rays(cb, &sbt, &sbt, &sbt, &vk::StridedDeviceAddressRegionKHR::default(), 8, 8, 1);
        device.end_command_buffer(cb).unwrap();
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).unwrap();
        device
            .queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&[cb])],
                fence,
            )
            .unwrap();
        device.wait_for_fences(&[fence], true, 5_000_000_000).unwrap();
        device.destroy_fence(fence, None);
        device.destroy_image_view(view_depth, None);
        device.destroy_image_view(view_arr, None);
        device.destroy_image_view(view_cube, None);
        device.destroy_image_view(view_mrt, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
    }

    let _ = server.join().expect("server thread").expect("Session::run");
    let _ = std::fs::remove_file(&sock);

    // 7. Assertions over what reached Session + MockBackend!
    let rec = ops.lock().unwrap();
    assert_eq!(rec.images.len(), 4);
    assert_eq!(rec.image_views.len(), 4);
    assert_eq!(rec.destroyed_views.len(), 4);
    // Verify Array & Cube views preserved view_type and subresource bounds.
    let v_arr = rec
        .image_views
        .iter()
        .find(|v| v.layer_count == 3)
        .expect("array view recorded");
    assert_eq!(v_arr.base_mip_level, 1);
    assert_eq!(v_arr.level_count, 2);
    assert_eq!(v_arr.base_array_layer, 1);
    let v_cube = rec
        .image_views
        .iter()
        .find(|v| v.layer_count == 6)
        .expect("cube view recorded");
    assert_eq!(v_cube.level_count, 2);

    // Verify samplers: compare_enable + anisotropy clamping when disabled.
    assert_eq!(rec.samplers.len(), 2);
    assert_eq!(rec.samplers[0].1.compare_enable, 1);
    assert_eq!(rec.samplers[0].1.max_anisotropy, 8.0);
    assert_eq!(rec.samplers[1].1.compare_enable, 0);
    assert_eq!(rec.samplers[1].1.max_anisotropy, 1.0);

    // Verify graphics pipeline decoded topology, polygon_mode, vertex attrib format 64.
    assert_eq!(rec.gfx_pipelines.len(), 1);
    let gp_blob = &rec.gfx_pipelines[0].1;
    assert_eq!(gp_blob.topology, Tier2PrimitiveTopology::TriangleFan);
    assert_eq!(gp_blob.primitive_restart_enable, true);
    assert_eq!(gp_blob.raster.as_ref().unwrap().polygon_mode, Tier2PolygonMode::Line);
    assert_eq!(
        gp_blob.vertex_input.attributes[1].format,
        VertexFormat::A2b10g10r10Unorm
    );

    // Verify RT pipeline + frame ops (including PushDescriptors with view_id and AS UPDATE mode=1).
    assert_eq!(rec.rt_pipelines.len(), 1);
    assert_eq!(rec.rt_pipelines[0].1, 3);
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::CopyBufToImg));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::CopyImgToBuf));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::Blit));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::ClearAttachments));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::TraceRays));
    let depth_only_rp = rec
        .frame_ops
        .iter()
        .find(|(op, body)| {
            *op == FrameOp::BeginRenderPass && body.len() == 44 && body[0..4] == [0, 0, 0, 0]
        })
        .map(|(_, body)| body.as_slice())
        .expect("depth-only BeginRenderPass 44B emitted");
    assert_eq!(&depth_only_rp[0..4], &0u32.to_le_bytes());
    assert_eq!(&depth_only_rp[36..40], &64u32.to_le_bytes());
    assert_eq!(&depth_only_rp[40..44], &64u32.to_le_bytes());

    let bind_desc_body = rec
        .frame_ops
        .iter()
        .find(|(op, _)| *op == FrameOp::BindDescriptors)
        .map(|(_, b)| b.as_slice())
        .expect("BindDescriptors emitted");
    // Descriptor binding 1 must carry `view_arr`'s view_id, NOT img_arr's raw id!
    let v_arr_id_bytes = v_arr.view_id.raw().to_le_bytes();
    assert!(
        bind_desc_body.windows(4).any(|w| w == v_arr_id_bytes),
        "descriptor write did not reference view_arr view_id {}",
        v_arr.view_id.raw()
    );

    let as_build_body = rec
        .frame_ops
        .iter()
        .find(|(op, _)| *op == FrameOp::BuildAccelerationStructures)
        .map(|(_, b)| b.as_slice())
        .expect("BuildAccelerationStructures emitted");
    let as_payload =
        BuildAccelerationStructuresCmd::from_bytes(as_build_body).expect("decode AS build cmd");
    assert_eq!(as_payload.entries.len(), 2);
    assert_eq!(as_payload.entries[0].mode, 0);
    assert_eq!(as_payload.entries[1].mode, 1);
    assert_eq!(as_payload.entries[1].src_as_id, as_payload.entries[1].dst_as_id);
}

#[test]
fn phase6b_descriptor_indexing_queries_indirect_count_wire_gate() {
    let sock_path = common::tmp_socket("rdna4_phase6b_wire");
    let _ = std::fs::remove_file(&sock_path);
    let _env_guard = common::EnvLock::set(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend_ops = Arc::clone(&ops);
    let phase6b_caps = HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
        | HandshakeResponse::CAPS_GPU_QUERIES
        | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT;

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let conn = Connection::wrap(stream).expect("wrap socket");
        let backend = Arc::new(MockFullRdna4Backend::new_with_caps(
            backend_ops,
            phase6b_caps,
        ));
        let _ = Session::new(conn, backend).run();
    });

    {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: icd_get_instance_proc_addr,
            })
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&inst_info, None) }.unwrap();
        let phys = unsafe { instance.enumerate_physical_devices() }.unwrap()[0];

        // 1. Capabilities, queue family timestamp bits, extensions, and features2/properties2.
        let mut di_props = vk::PhysicalDeviceDescriptorIndexingProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut di_props);
        unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
        assert_eq!(props2.properties.limits.timestamp_compute_and_graphics, vk::TRUE);
        assert_eq!(props2.properties.limits.timestamp_period, 10.0);
        assert_eq!(di_props.shader_storage_buffer_array_non_uniform_indexing_native, vk::TRUE);
        assert_eq!(di_props.shader_sampled_image_array_non_uniform_indexing_native, vk::TRUE);
        assert_eq!(di_props.max_descriptor_set_update_after_bind_sampled_images, 1024);

        let qf = unsafe { instance.get_physical_device_queue_family_properties(phys) };
        assert_eq!(qf[0].timestamp_valid_bits, 64);

        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.unwrap();
        assert!(exts.iter().any(|e| {
            let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
            name.to_bytes() == b"VK_EXT_descriptor_indexing" && e.spec_version == 2
        }));

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v11)
            .push_next(&mut v12);
        unsafe { instance.get_physical_device_features2(phys, &mut f2) };
        assert_eq!(v11.shader_draw_parameters, vk::TRUE);
        assert_eq!(v12.draw_indirect_count, vk::TRUE);
        assert_eq!(v12.host_query_reset, vk::TRUE);
        assert_eq!(v12.descriptor_indexing, vk::TRUE);
        assert_eq!(v12.shader_sampled_image_array_non_uniform_indexing, vk::TRUE);
        assert_eq!(v12.shader_storage_buffer_array_non_uniform_indexing, vk::TRUE);
        assert_eq!(v12.descriptor_binding_partially_bound, vk::TRUE);
        assert_eq!(v12.descriptor_binding_variable_descriptor_count, vk::TRUE);
        assert_eq!(v12.runtime_descriptor_array, vk::TRUE);
        assert_eq!(v12.scalar_block_layout, vk::TRUE);
        assert_eq!(v12.uniform_buffer_standard_layout, vk::TRUE);

        let dev_exts = [
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_synchronization2".as_ptr(),
            c"VK_EXT_descriptor_indexing".as_ptr(),
        ];
        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];
        let mut en_v11 = vk::PhysicalDeviceVulkan11Features::default().shader_draw_parameters(true);
        let mut en_v12 = vk::PhysicalDeviceVulkan12Features::default()
            .draw_indirect_count(true)
            .host_query_reset(true)
            .descriptor_indexing(true)
            .shader_sampled_image_array_non_uniform_indexing(true)
            .shader_storage_buffer_array_non_uniform_indexing(true)
            .descriptor_binding_partially_bound(true)
            .descriptor_binding_variable_descriptor_count(true)
            .runtime_descriptor_array(true)
            .scalar_block_layout(true)
            .uniform_buffer_standard_layout(true);
        let dev_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_info)
            .enabled_extension_names(&dev_exts)
            .push_next(&mut en_v11)
            .push_next(&mut en_v12);
        let device = unsafe { instance.create_device(phys, &dev_ci, None) }.unwrap();
        let queue = unsafe { device.get_device_queue(0, 0) };

        // 2. DescriptorSetLayoutBindingFlags + VariableDescriptorCount + sparse BindDescriptorArray.
        let binding_flags = [
            vk::DescriptorBindingFlags::PARTIALLY_BOUND
                | vk::DescriptorBindingFlags::VARIABLE_DESCRIPTOR_COUNT,
        ];
        let mut bf_ci = vk::DescriptorSetLayoutBindingFlagsCreateInfo::default()
            .binding_flags(&binding_flags);
        let dsl_bindings = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(8)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        let dsl_ci = vk::DescriptorSetLayoutCreateInfo::default()
            .bindings(&dsl_bindings)
            .push_next(&mut bf_ci);
        let dsl = unsafe { device.create_descriptor_set_layout(&dsl_ci, None) }.unwrap();

        let pl = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
                None,
            )
        }
        .unwrap();

        let dp = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(2)
                    .pool_sizes(&[vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 16,
                    }]),
                None,
            )
        }
        .unwrap();
        let var_counts = [4u32];
        let mut vdc_ai = vk::DescriptorSetVariableDescriptorCountAllocateInfo::default()
            .descriptor_counts(&var_counts);
        let ds = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(dp)
                    .set_layouts(&[dsl])
                    .push_next(&mut vdc_ai),
            )
        }
        .unwrap()[0];

        let mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(4096)
                    .memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(4096)
                    .usage(
                        vk::BufferUsageFlags::STORAGE_BUFFER
                            | vk::BufferUsageFlags::INDIRECT_BUFFER
                            | vk::BufferUsageFlags::TRANSFER_DST,
                    ),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_buffer_memory(buf, mem, 0) }.unwrap();

        let bi_0 = [vk::DescriptorBufferInfo::default().buffer(buf).offset(0).range(64)];
        let bi_23 = [
            vk::DescriptorBufferInfo::default().buffer(buf).offset(64).range(64),
            vk::DescriptorBufferInfo::default().buffer(buf).offset(128).range(64),
        ];
        unsafe {
            device.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(ds)
                        .dst_binding(0)
                        .dst_array_element(0)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&bi_0),
                    vk::WriteDescriptorSet::default()
                        .dst_set(ds)
                        .dst_binding(0)
                        .dst_array_element(2)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&bi_23),
                ],
                &[],
            );
        }

        // 3. Query pools + DrawIndirectCount + DrawIndexedIndirectCount + CopyQueryPoolResults.
        let ts_qp = unsafe {
            device.create_query_pool(
                &vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(2),
                None,
            )
        }
        .unwrap();
        let occ_qp = unsafe {
            device.create_query_pool(
                &vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::OCCLUSION)
                    .query_count(2),
                None,
            )
        }
        .unwrap();

        let cp = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(0),
                None,
            )
        }
        .unwrap();
        let cb = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cp)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .unwrap()[0];

        unsafe {
            device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).unwrap();
            device.cmd_reset_query_pool(cb, ts_qp, 0, 2);
            device.cmd_reset_query_pool(cb, occ_qp, 0, 2);
            device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::COMPUTE, pl, 0, &[ds], &[]);
            device.cmd_write_timestamp(cb, vk::PipelineStageFlags::TOP_OF_PIPE, ts_qp, 0);
            device.cmd_begin_query(cb, occ_qp, 0, vk::QueryControlFlags::PRECISE);
            device.cmd_draw_indirect_count(cb, buf, 0, buf, 256, 4, 16);
            device.cmd_draw_indexed_indirect_count(cb, buf, 64, buf, 256, 4, 20);
            device.cmd_end_query(cb, occ_qp, 0);
            device.cmd_write_timestamp2(cb, vk::PipelineStageFlags2::ALL_COMMANDS, ts_qp, 1);
            device.cmd_copy_query_pool_results(
                cb,
                occ_qp,
                0,
                1,
                buf,
                512,
                16,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            );
            device.end_command_buffer(cb).unwrap();
            device
                .queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&[cb])], vk::Fence::null())
                .unwrap();
        }

        // Read back hardware query pool results + check NOT_READY for un-written query 1 + host reset.
        let mut ts_out = [[0u64; 2]; 2]; // value+avail x2
        unsafe {
            device.get_query_pool_results(
                ts_qp,
                0,
                &mut ts_out,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY | vk::QueryResultFlags::WAIT,
            )
        }
        .unwrap();
        assert_eq!(ts_out, [[1000, 1], [1500, 1]]);

        let mut occ_pair = [[0u64; 2]; 2];
        let not_ready_res = unsafe {
            device.get_query_pool_results(
                occ_qp,
                0,
                &mut occ_pair,
                vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WITH_AVAILABILITY,
            )
        };
        assert_eq!(not_ready_res, Err(vk::Result::NOT_READY));
        assert_eq!(occ_pair, [[42, 1], [0, 0]]);

        unsafe { device.reset_query_pool(ts_qp, 0, 2) };
        let mut ts_after_reset = [0u64; 2];
        assert_eq!(
            unsafe {
                device.get_query_pool_results(
                    ts_qp,
                    0,
                    &mut ts_after_reset,
                    vk::QueryResultFlags::TYPE_64,
                )
            },
            Err(vk::Result::NOT_READY)
        );

        unsafe {
            device.destroy_query_pool(ts_qp, None);
            device.destroy_query_pool(occ_qp, None);
            device.destroy_command_pool(cp, None);
            device.destroy_buffer(buf, None);
            device.free_memory(mem, None);
            device.destroy_descriptor_pool(dp, None);
            device.destroy_pipeline_layout(pl, None);
            device.destroy_descriptor_set_layout(dsl, None);
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }

    srv.join().expect("server thread cleanly exits");

    let rec = ops.lock().unwrap();
    let arr_cmds: Vec<BindDescriptorArrayCmd> = rec
        .frame_ops
        .iter()
        .filter(|(op, _)| *op == FrameOp::BindDescriptorArray)
        .map(|(_, b)| BindDescriptorArrayCmd::from_bytes(b).unwrap())
        .collect();
    assert_eq!(arr_cmds.len(), 2);
    assert_eq!(arr_cmds[0].first_array_element, 0);
    assert_eq!(arr_cmds[0].entries.len(), 1);
    assert_eq!(arr_cmds[1].first_array_element, 2);
    assert_eq!(arr_cmds[1].entries.len(), 2);
    assert_eq!(arr_cmds[1].entries[0].offset, 64);
    assert_eq!(arr_cmds[1].entries[1].offset, 128);

    let dic_cmds: Vec<DrawIndirectCountCmd> = rec
        .frame_ops
        .iter()
        .filter(|(op, _)| *op == FrameOp::DrawIndirectCount)
        .map(|(_, b)| DrawIndirectCountCmd::from_bytes(b).unwrap())
        .collect();
    assert_eq!(dic_cmds.len(), 1);
    assert_eq!(dic_cmds[0].count_offset, 256);
    assert_eq!(dic_cmds[0].max_draw_count, 4);
    assert_eq!(dic_cmds[0].stride, 16);

    let diic_cmds: Vec<DrawIndexedIndirectCountCmd> = rec
        .frame_ops
        .iter()
        .filter(|(op, _)| *op == FrameOp::DrawIndexedIndirectCount)
        .map(|(_, b)| DrawIndexedIndirectCountCmd::from_bytes(b).unwrap())
        .collect();
    assert_eq!(diic_cmds.len(), 1);
    assert_eq!(diic_cmds[0].offset, 64);
    assert_eq!(diic_cmds[0].count_offset, 256);
    assert_eq!(diic_cmds[0].stride, 20);

    let copy_cmds: Vec<CopyQueryPoolResultsCmd> = rec
        .frame_ops
        .iter()
        .filter(|(op, _)| *op == FrameOp::CopyQueryPoolResults)
        .map(|(_, b)| CopyQueryPoolResultsCmd::from_bytes(b).unwrap())
        .collect();
    assert_eq!(copy_cmds.len(), 1);
    assert_eq!(copy_cmds[0].dst_offset, 512);
    assert_eq!(copy_cmds[0].stride, 16);
    assert_eq!(copy_cmds[0].flags, 1 | 4);
    assert_eq!(rec.reset_query_pools.len(), 1);
    assert_eq!(rec.destroyed_query_pools.len(), 2);
    assert!(rec.query_pools.is_empty());
}

#[test]
fn wave7_msaa_timeline_i64_f16_and_templates_wire_gate() {
    use ash::vk::Handle;
    use std::ffi::c_void;
    use std::time::Duration;

    let sock_path = common::tmp_socket("rdna4_wave7_wire");
    let _ = std::fs::remove_file(&sock_path);
    let _env_guard = common::EnvLock::set(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend_ops = Arc::clone(&ops);
    let wave7_caps = HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
        | HandshakeResponse::CAPS_MSAA_4X
        | HandshakeResponse::CAPS_TIMELINE_SEMAPHORE
        | HandshakeResponse::CAPS_SHADER_I64_F16;

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let conn = Connection::wrap(stream).expect("wrap socket");
        let backend = Arc::new(MockFullRdna4Backend::new_with_caps(
            backend_ops,
            wave7_caps,
        ));
        let _ = Session::new(conn, backend).run();
    });

    {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: icd_get_instance_proc_addr,
            })
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&inst_info, None) }.unwrap();
        let phys = unsafe { instance.enumerate_physical_devices() }.unwrap()[0];

        let mut v12_props = vk::PhysicalDeviceVulkan12Properties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut v12_props);
        unsafe { instance.get_physical_device_properties2(phys, &mut props2) };
        let sc14 = vk::SampleCountFlags::TYPE_1 | vk::SampleCountFlags::TYPE_4;
        assert!(props2.properties.limits.framebuffer_color_sample_counts.contains(sc14));
        assert!(props2.properties.limits.framebuffer_depth_sample_counts.contains(sc14));
        assert_eq!(props2.properties.limits.storage_image_sample_counts, vk::SampleCountFlags::TYPE_1);
        assert!(v12_props.framebuffer_integer_color_sample_counts.contains(sc14));

        let ifp_rgba = unsafe {
            instance.get_physical_device_image_format_properties(
                phys,
                vk::Format::R8G8B8A8_UNORM,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
                vk::ImageCreateFlags::empty(),
            )
        }
        .unwrap();
        assert_eq!(ifp_rgba.sample_counts, sc14);

        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.unwrap();
        assert!(exts.iter().any(|e| {
            let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
            name.to_bytes() == b"VK_KHR_timeline_semaphore" && e.spec_version == 2
        }));

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v11)
            .push_next(&mut v12);
        unsafe { instance.get_physical_device_features2(phys, &mut f2) };
        assert_eq!(f2.features.shader_int64, vk::TRUE);
        assert_eq!(v11.storage_buffer16_bit_access, vk::TRUE);
        assert_eq!(v12.timeline_semaphore, vk::TRUE);
        assert_eq!(v12.shader_buffer_int64_atomics, vk::TRUE);
        assert_eq!(v12.shader_float16, vk::TRUE);

        let dev_exts = [
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_synchronization2".as_ptr(),
            c"VK_KHR_timeline_semaphore".as_ptr(),
            c"VK_KHR_push_descriptor".as_ptr(),
        ];
        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];
        let en_core = vk::PhysicalDeviceFeatures::default().shader_int64(true);
        let mut en_v11 = vk::PhysicalDeviceVulkan11Features::default().storage_buffer16_bit_access(true);
        let mut en_v12 = vk::PhysicalDeviceVulkan12Features::default()
            .timeline_semaphore(true)
            .shader_buffer_int64_atomics(true)
            .shader_float16(true);
        let dev_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_info)
            .enabled_extension_names(&dev_exts)
            .enabled_features(&en_core)
            .push_next(&mut en_v11)
            .push_next(&mut en_v12);
        let device = unsafe { instance.create_device(phys, &dev_ci, None) }.unwrap();
        let queue = unsafe { device.get_device_queue(0, 0) };

        // 4x MSAA image + 1x resolve target + D32F 4x image.
        let mem_msaa = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(256 * 1024).memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let mem_dst = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(256 * 1024).memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let mem_buf = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(4096).memory_type_index(0),
                None,
            )
        }
        .unwrap();

        let msaa_ci = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D { width: 64, height: 64, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_4)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC);
        let msaa_img = unsafe { device.create_image(&msaa_ci, None) }.unwrap();
        let reqs = unsafe { device.get_image_memory_requirements(msaa_img) };
        assert_eq!((reqs.size, reqs.alignment), (65_536, 65_536));
        unsafe { device.bind_image_memory(msaa_img, mem_msaa, 0) }.unwrap();

        let dst_img = unsafe {
            device.create_image(
                &vk::ImageCreateInfo {
                    samples: vk::SampleCountFlags::TYPE_1,
                    usage: vk::ImageUsageFlags::COLOR_ATTACHMENT
                        | vk::ImageUsageFlags::TRANSFER_SRC
                        | vk::ImageUsageFlags::TRANSFER_DST,
                    ..msaa_ci
                },
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_image_memory(dst_img, mem_dst, 0) }.unwrap();

        let subr = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let msaa_view = unsafe {
            device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(msaa_img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(subr),
                None,
            )
        }
        .unwrap();
        let dst_view = unsafe {
            device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(dst_img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(subr),
                None,
            )
        }
        .unwrap();

        let buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(256)
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_buffer_memory(buf, mem_buf, 0) }.unwrap();

        let dsl = unsafe {
            device.create_descriptor_set_layout(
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
        .unwrap();
        let pl = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
                None,
            )
        }
        .unwrap();
        let dp = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&[vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_BUFFER,
                        descriptor_count: 1,
                    }]),
                None,
            )
        }
        .unwrap();
        let ds = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(dp)
                    .set_layouts(&[dsl]),
            )
        }
        .unwrap()[0];

        let tmpl_entries = [vk::DescriptorUpdateTemplateEntry::default()
            .dst_binding(0)
            .descriptor_count(1)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .offset(0)
            .stride(24)];
        let tmpl_ds = unsafe {
            device.create_descriptor_update_template(
                &vk::DescriptorUpdateTemplateCreateInfo::default()
                    .descriptor_update_entries(&tmpl_entries)
                    .template_type(vk::DescriptorUpdateTemplateType::DESCRIPTOR_SET)
                    .descriptor_set_layout(dsl),
                None,
            )
        }
        .unwrap();
        let tmpl_push = unsafe {
            device.create_descriptor_update_template(
                &vk::DescriptorUpdateTemplateCreateInfo::default()
                    .descriptor_update_entries(&tmpl_entries)
                    .template_type(vk::DescriptorUpdateTemplateType::PUSH_DESCRIPTORS_KHR)
                    .pipeline_bind_point(vk::PipelineBindPoint::COMPUTE)
                    .pipeline_layout(pl)
                    .set(0),
                None,
            )
        }
        .unwrap();
        let dbi = vk::DescriptorBufferInfo::default().buffer(buf).offset(0).range(128);
        unsafe {
            device.update_descriptor_set_with_template(
                ds,
                tmpl_ds,
                (&dbi as *const vk::DescriptorBufferInfo).cast(),
            );
        }

        let cp = unsafe {
            device.create_command_pool(&vk::CommandPoolCreateInfo::default(), None)
        }
        .unwrap();
        let cb = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cp)
                    .command_buffer_count(1),
            )
        }
        .unwrap()[0];
        unsafe {
            device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).unwrap();
            let push_khr = vk::CommandBuffer::from_raw(cb.as_raw());
            let push_fn_ptr = instance
                .get_device_proc_addr(device.handle(), c"vkCmdPushDescriptorSetWithTemplateKHR".as_ptr())
                .expect("vkCmdPushDescriptorSetWithTemplateKHR");
            let push_fn: unsafe extern "C" fn(vk::CommandBuffer, vk::DescriptorUpdateTemplate, vk::PipelineLayout, u32, *const c_void) =
                std::mem::transmute(push_fn_ptr);
            push_fn(push_khr, tmpl_push, pl, 0, (&dbi as *const vk::DescriptorBufferInfo).cast());

            let catt = vk::RenderingAttachmentInfo::default()
                .image_view(msaa_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .resolve_mode(vk::ResolveModeFlags::AVERAGE)
                .resolve_image_view(dst_view)
                .resolve_image_layout(vk::ImageLayout::GENERAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::DONT_CARE);
            let ri = vk::RenderingInfo::default()
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 64, height: 64 },
                })
                .layer_count(1)
                .color_attachments(std::slice::from_ref(&catt));
            device.cmd_begin_rendering(cb, &ri);
            device.cmd_end_rendering(cb);
            device.cmd_resolve_image2(
                cb,
                &vk::ResolveImageInfo2::default()
                    .src_image(msaa_img)
                    .src_image_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .dst_image(dst_img)
                    .dst_image_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .regions(&[vk::ImageResolve2::default()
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
                        .extent(vk::Extent3D { width: 16, height: 16, depth: 1 })]),
            );
            device.end_command_buffer(cb).unwrap();
        }

        // Cross-thread Vulkan 1.2 timeline semaphore synchronization.
        let mut stci = vk::SemaphoreTypeCreateInfo::default()
            .semaphore_type(vk::SemaphoreType::TIMELINE)
            .initial_value(0);
        let tsem = unsafe {
            device.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut stci), None)
        }
        .unwrap();
        assert_eq!(unsafe { device.get_semaphore_counter_value(tsem) }, Ok(0));
        assert_eq!(
            unsafe {
                device.wait_semaphores(
                    &vk::SemaphoreWaitInfo::default()
                        .semaphores(&[tsem])
                        .values(&[1]),
                    0,
                )
            },
            Err(vk::Result::TIMEOUT)
        );

        let d2 = device.clone();
        let q_raw = queue.as_raw();
        let cb_raw = cb.as_raw();
        let sem_raw = tsem.as_raw();
        let submitter = thread::spawn(move || {
            let q2 = vk::Queue::from_raw(q_raw);
            let s2 = vk::Semaphore::from_raw(sem_raw);
            let cb2 = vk::CommandBuffer::from_raw(cb_raw);
            let wait_1 = [1u64];
            let sig_2 = [2u64];
            let mut tssi = vk::TimelineSemaphoreSubmitInfo::default()
                .wait_semaphore_values(&wait_1)
                .signal_semaphore_values(&sig_2);
            let si = vk::SubmitInfo::default()
                .wait_semaphores(std::slice::from_ref(&s2))
                .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS])
                .command_buffers(std::slice::from_ref(&cb2))
                .signal_semaphores(std::slice::from_ref(&s2))
                .push_next(&mut tssi);
            unsafe { d2.queue_submit(q2, &[si], vk::Fence::null()) }.unwrap();
            unsafe {
                d2.wait_semaphores(
                    &vk::SemaphoreWaitInfo::default()
                        .semaphores(&[s2])
                        .values(&[2]),
                    2_000_000_000,
                )
            }
            .unwrap();
        });
        thread::sleep(Duration::from_millis(15));
        unsafe {
            device.signal_semaphore(&vk::SemaphoreSignalInfo::default().semaphore(tsem).value(1))
        }
        .unwrap();
        submitter.join().unwrap();

        unsafe {
            device.queue_submit2(
                queue,
                &[vk::SubmitInfo2::default()
                    .wait_semaphore_infos(&[vk::SemaphoreSubmitInfo::default()
                        .semaphore(tsem)
                        .value(2)])
                    .command_buffer_infos(&[vk::CommandBufferSubmitInfo::default()
                        .command_buffer(cb)])
                    .signal_semaphore_infos(&[vk::SemaphoreSubmitInfo::default()
                        .semaphore(tsem)
                        .value(3)])],
                vk::Fence::null(),
            )
        }
        .unwrap();
        assert_eq!(unsafe { device.get_semaphore_counter_value(tsem) }, Ok(3));

        unsafe {
            device.destroy_semaphore(tsem, None);
            device.destroy_descriptor_update_template(tmpl_ds, None);
            device.destroy_descriptor_update_template(tmpl_push, None);
            device.destroy_command_pool(cp, None);
            device.destroy_buffer(buf, None);
            device.free_memory(mem_buf, None);
            device.destroy_image_view(msaa_view, None);
            device.destroy_image_view(dst_view, None);
            device.destroy_image(msaa_img, None);
            device.destroy_image(dst_img, None);
            device.free_memory(mem_msaa, None);
            device.free_memory(mem_dst, None);
            device.destroy_descriptor_pool(dp, None);
            device.destroy_pipeline_layout(pl, None);
            device.destroy_descriptor_set_layout(dsl, None);
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }

    srv.join().expect("server thread cleanly exits");

    let rec = ops.lock().unwrap();
    assert_eq!(rec.images.len(), 2);
    assert_eq!(rec.images[0].1.samples, 4);
    assert_eq!(rec.images[1].1.samples, 1);
    let resolve_cmds: Vec<aqueduct_gpu::frame::ResolveImageCmd> = rec
        .frame_ops
        .iter()
        .filter(|(op, _)| *op == FrameOp::ResolveImage)
        .map(|(_, b)| aqueduct_gpu::frame::ResolveImageCmd::from_bytes(b).unwrap())
        .collect();
    assert_eq!(resolve_cmds.len(), 4);
    assert_eq!(resolve_cmds[0].regions[0].width, 64);
    assert_eq!(resolve_cmds[1].regions[0].width, 16);
}

#[test]
fn wave8_extended_cmds_features_properties_and_swapchain_wire_gate() {
    use std::ffi::c_void;

    let sock_path = common::tmp_socket("rdna4_wave8_wire");
    let _ = std::fs::remove_file(&sock_path);
    let _env_guard = common::EnvLock::set(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend_ops = Arc::clone(&ops);
    let wave8_caps = HandshakeResponse::CAPS_SHADER_I8_I16_DOT
        | HandshakeResponse::CAPS_EXTENDED_CMDS
        | HandshakeResponse::CAPS_SHARE_SURFACE;

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let conn = Connection::wrap(stream).expect("wrap socket");
        let backend = Arc::new(MockFullRdna4Backend::new_with_caps(
            backend_ops,
            wave8_caps,
        ));
        let _ = Session::new(conn, backend).run();
    });

    {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: icd_get_instance_proc_addr,
            })
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let inst_exts = [c"VK_KHR_surface".as_ptr(), c"VK_EXT_atrium_surface".as_ptr()];
        let inst_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&inst_exts);
        let instance = unsafe { entry.create_instance(&inst_info, None) }.unwrap();
        let phys = unsafe { instance.enumerate_physical_devices() }.unwrap()[0];

        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.unwrap();
        for req_ext in [
            b"VK_KHR_swapchain".as_slice(),
            b"VK_KHR_shader_integer_dot_product".as_slice(),
            b"VK_KHR_8bit_storage".as_slice(),
            b"VK_KHR_16bit_storage".as_slice(),
            b"VK_KHR_shader_terminate_invocation".as_slice(),
            b"VK_KHR_zero_initialize_workgroup_memory".as_slice(),
            b"VK_KHR_sampler_mirror_clamp_to_edge".as_slice(),
        ] {
            assert!(
                exts.iter().any(|e| {
                    let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                    name.to_bytes() == req_ext
                }),
                "missing device extension {:?}",
                std::str::from_utf8(req_ext)
            );
        }

        let mut dot_props = vk::PhysicalDeviceShaderIntegerDotProductProperties::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut dot_props);
        unsafe { instance.get_physical_device_properties2(phys, &mut p2) };
        assert_eq!(dot_props.integer_dot_product4x8_bit_packed_unsigned_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product4x8_bit_packed_signed_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product4x8_bit_packed_mixed_signedness_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product_accumulating_saturating4x8_bit_packed_signed_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product_accumulating_saturating4x8_bit_packed_unsigned_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product16_bit_signed_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product32_bit_signed_accelerated, vk::TRUE);
        assert_eq!(dot_props.integer_dot_product64_bit_signed_accelerated, vk::FALSE);

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut v12 = vk::PhysicalDeviceVulkan12Features::default();
        let mut v13 = vk::PhysicalDeviceVulkan13Features::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v11)
            .push_next(&mut v12)
            .push_next(&mut v13);
        unsafe { instance.get_physical_device_features2(phys, &mut f2) };
        assert_eq!(f2.features.logic_op, vk::TRUE);
        assert_eq!(f2.features.multi_draw_indirect, vk::TRUE);
        assert_eq!(f2.features.draw_indirect_first_instance, vk::TRUE);
        assert_eq!(f2.features.vertex_pipeline_stores_and_atomics, vk::TRUE);
        assert_eq!(f2.features.shader_int16, vk::TRUE);
        assert_eq!(f2.features.shader_storage_image_extended_formats, vk::TRUE);
        assert_eq!(v11.uniform_and_storage_buffer16_bit_access, vk::TRUE);
        assert_eq!(v12.storage_buffer8_bit_access, vk::TRUE);
        assert_eq!(v12.uniform_and_storage_buffer8_bit_access, vk::TRUE);
        assert_eq!(v12.shader_int8, vk::TRUE);
        assert_eq!(v12.sampler_mirror_clamp_to_edge, vk::TRUE);
        assert_eq!(v13.shader_terminate_invocation, vk::TRUE);
        assert_eq!(v13.shader_integer_dot_product, vk::TRUE);
        assert_eq!(v13.shader_zero_initialize_workgroup_memory, vk::TRUE);

        let dev_exts = [
            c"VK_KHR_swapchain".as_ptr(),
            c"VK_KHR_dynamic_rendering".as_ptr(),
            c"VK_KHR_shader_integer_dot_product".as_ptr(),
            c"VK_KHR_8bit_storage".as_ptr(),
            c"VK_KHR_16bit_storage".as_ptr(),
            c"VK_KHR_shader_terminate_invocation".as_ptr(),
            c"VK_KHR_zero_initialize_workgroup_memory".as_ptr(),
            c"VK_KHR_sampler_mirror_clamp_to_edge".as_ptr(),
        ];
        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];
        let en_core = vk::PhysicalDeviceFeatures::default()
            .logic_op(true)
            .multi_draw_indirect(true)
            .draw_indirect_first_instance(true)
            .vertex_pipeline_stores_and_atomics(true)
            .shader_int16(true)
            .shader_storage_image_extended_formats(true);
        let mut en_v11 = vk::PhysicalDeviceVulkan11Features::default()
            .uniform_and_storage_buffer16_bit_access(true);
        let mut en_v12 = vk::PhysicalDeviceVulkan12Features::default()
            .storage_buffer8_bit_access(true)
            .uniform_and_storage_buffer8_bit_access(true)
            .shader_int8(true)
            .sampler_mirror_clamp_to_edge(true);
        let mut en_v13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .shader_terminate_invocation(true)
            .shader_integer_dot_product(true)
            .shader_zero_initialize_workgroup_memory(true);
        let dev_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_info)
            .enabled_extension_names(&dev_exts)
            .enabled_features(&en_core)
            .push_next(&mut en_v11)
            .push_next(&mut en_v12)
            .push_next(&mut en_v13);
        let device = unsafe { instance.create_device(phys, &dev_ci, None) }.unwrap();
        let queue = unsafe { device.get_device_queue(0, 0) };

        // MirrorClampToEdge sampler.
        let sampler = unsafe {
            device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::MIRROR_CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
        }
        .unwrap();

        // Graphics pipeline with logicOp=XOR and CONSTANT_COLOR blend factor.
        let vs_words = spv_vs_pos_col();
        let fs_words = {
            let mut b = Builder::new();
            b.capability(Capability::Shader);
            b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
            let void = b.type_void();
            let f32_t = b.type_float(32, None);
            let v4f = b.type_vector(f32_t, 4);
            let p_in = b.type_pointer(None, StorageClass::Input, v4f);
            let p_out = b.type_pointer(None, StorageClass::Output, v4f);
            let in_c = b.variable(p_in, None, StorageClass::Input, None);
            let out_c = b.variable(p_out, None, StorageClass::Output, None);
            b.decorate(in_c, Decoration::Location, [Operand::LiteralBit32(0)]);
            b.decorate(out_c, Decoration::Location, [Operand::LiteralBit32(0)]);
            let fn_t = b.type_function(void, []);
            let m = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
            b.begin_block(None).unwrap();
            let v = b.load(v4f, None, in_c, None, []).unwrap();
            b.store(out_c, v, None, []).unwrap();
            b.ret().unwrap();
            b.end_function().unwrap();
            b.entry_point(ExecutionModel::Fragment, m, "main", [in_c, out_c]);
            b.execution_mode(m, rspirv::spirv::ExecutionMode::OriginUpperLeft, []);
            assemble(b)
        };
        let vs_mod = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vs_words), None)
        }
        .unwrap();
        let fs_mod = unsafe {
            device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&fs_words), None)
        }
        .unwrap();
        let pl = unsafe {
            device.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default(), None)
        }
        .unwrap();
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
        let vp_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::CONSTANT_COLOR)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_CONSTANT_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb_state = vk::PipelineColorBlendStateCreateInfo::default()
            .logic_op_enable(true)
            .logic_op(vk::LogicOp::XOR)
            .attachments(&blend_att);
        let mut render_info = vk::PipelineRenderingCreateInfo::default()
            .color_attachment_formats(&[vk::Format::R8G8B8A8_UNORM]);
        let gp_ci = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp_state)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .color_blend_state(&cb_state)
            .layout(pl)
            .push_next(&mut render_info);
        let gfx_pipe = unsafe {
            device.create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None)
        }
        .unwrap()[0];

        // Buffer + color image + depth/stencil image.
        let mem_buf = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(4096).memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(256)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::STORAGE_BUFFER),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_buffer_memory(buf, mem_buf, 0) }.unwrap();

        let mem_color = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(64 * 1024).memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let color_img = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: 16, height: 16, depth: 1 })
                    .mip_levels(2)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::COLOR_ATTACHMENT),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_image_memory(color_img, mem_color, 0) }.unwrap();

        let mem_ds = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(64 * 1024).memory_type_index(0),
                None,
            )
        }
        .unwrap();
        let ds_img = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::D24_UNORM_S8_UINT)
                    .extent(vk::Extent3D { width: 16, height: 16, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_image_memory(ds_img, mem_ds, 0) }.unwrap();

        let cp = unsafe {
            device.create_command_pool(&vk::CommandPoolCreateInfo::default(), None)
        }
        .unwrap();
        let cb = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cp)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .unwrap()[0];

        unsafe {
            device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default())
        }
        .unwrap();
        let update_words: [u32; 4] = [0x11223344, 0x55667788, 0x99aabbcc, 0xddeeff00];
        let update_bytes: Vec<u8> = update_words.iter().flat_map(|w| w.to_le_bytes()).collect();
        unsafe { device.cmd_update_buffer(cb, buf, 16, &update_bytes) };
        let color_clear = vk::ClearColorValue { float32: [0.25, 0.5, 0.75, 1.0] };
        let color_range = [vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: vk::REMAINING_MIP_LEVELS,
            base_array_layer: 0,
            layer_count: vk::REMAINING_ARRAY_LAYERS,
        }];
        unsafe {
            device.cmd_clear_color_image(
                cb,
                color_img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &color_clear,
                &color_range,
            );
        }
        let ds_clear = vk::ClearDepthStencilValue { depth: 0.5, stencil: 0x3a };
        let ds_range = [vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        }];
        unsafe {
            device.cmd_clear_depth_stencil_image(
                cb,
                ds_img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &ds_clear,
                &ds_range,
            );
        }
        unsafe { device.cmd_set_blend_constants(cb, &[0.1, 0.2, 0.3, 0.4]) };
        unsafe { device.cmd_dispatch_base(cb, 2, 1, 0, 2, 2, 1) };
        unsafe { device.cmd_dispatch_base(cb, 0, 0, 0, 1, 1, 1) };
        unsafe { device.end_command_buffer(cb) }.unwrap();

        unsafe {
            device.queue_submit(
                queue,
                &[vk::SubmitInfo::default().command_buffers(&[cb])],
                vk::Fence::null(),
            )
        }
        .unwrap();

        // AtriumSurface + Swapchain present + oldSwapchain recreation + teardown.
        type FnCreateAtriumSurface = unsafe extern "C" fn(
            vk::Instance, *const c_void, *const c_void, *mut vk::SurfaceKHR
        ) -> vk::Result;
        let create_surf: FnCreateAtriumSurface = unsafe {
            std::mem::transmute(
                icd_get_instance_proc_addr(instance.handle(), c"vkCreateAtriumSurfaceEXT".as_ptr())
                    .expect("vkCreateAtriumSurfaceEXT"),
            )
        };
        let mut surface = vk::SurfaceKHR::null();
        let surf_ci: [u32; 6] = [1000230000, 0, 0, 0, 0, 99];
        assert_eq!(
            unsafe { create_surf(instance.handle(), surf_ci.as_ptr().cast(), std::ptr::null(), &mut surface) },
            vk::Result::SUCCESS
        );
        let khr_surf = ash::khr::surface::Instance::new(&entry, &instance);
        let khr_sc = ash::khr::swapchain::Device::new(&instance, &device);
        let sc1 = unsafe {
            khr_sc.create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(surface)
                    .min_image_count(2)
                    .image_format(vk::Format::R8G8B8A8_UNORM)
                    .image_extent(vk::Extent2D { width: 64, height: 64 })
                    .image_array_layers(1)
                    .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT),
                None,
            )
        }
        .unwrap();
        let acq_sem = unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.unwrap();
        let ren_sem = unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.unwrap();
        let (idx, _) = unsafe { khr_sc.acquire_next_image(sc1, u64::MAX, acq_sem, vk::Fence::null()) }.unwrap();
        unsafe {
            device.queue_submit(
                queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&[acq_sem])
                    .wait_dst_stage_mask(&[vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT])
                    .signal_semaphores(&[ren_sem])],
                vk::Fence::null(),
            )
        }
        .unwrap();
        let mut results = [vk::Result::ERROR_UNKNOWN];
        unsafe {
            khr_sc.queue_present(
                queue,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&[ren_sem])
                    .swapchains(&[sc1])
                    .image_indices(&[idx])
                    .results(&mut results),
            )
        }
        .unwrap();
        assert_eq!(results[0], vk::Result::SUCCESS);

        let sc2 = unsafe {
            khr_sc.create_swapchain(
                &vk::SwapchainCreateInfoKHR::default()
                    .surface(surface)
                    .min_image_count(2)
                    .image_format(vk::Format::R8G8B8A8_UNORM)
                    .image_extent(vk::Extent2D { width: 128, height: 128 })
                    .image_array_layers(1)
                    .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
                    .old_swapchain(sc1),
                None,
            )
        }
        .unwrap();
        unsafe {
            khr_sc.destroy_swapchain(sc1, None);
            khr_sc.destroy_swapchain(sc2, None);
            khr_surf.destroy_surface(surface, None);
            device.destroy_semaphore(acq_sem, None);
            device.destroy_semaphore(ren_sem, None);
            device.destroy_command_pool(cp, None);
            device.destroy_pipeline(gfx_pipe, None);
            device.destroy_pipeline_layout(pl, None);
            device.destroy_shader_module(vs_mod, None);
            device.destroy_shader_module(fs_mod, None);
            device.destroy_sampler(sampler, None);
            device.destroy_image(color_img, None);
            device.destroy_image(ds_img, None);
            device.free_memory(mem_color, None);
            device.free_memory(mem_ds, None);
            device.destroy_buffer(buf, None);
            device.free_memory(mem_buf, None);
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }

    srv.join().expect("server thread cleanly exits");

    let rec = ops.lock().unwrap();
    assert_eq!(rec.samplers.len(), 1);
    assert_eq!(rec.samplers[0].1.address_modes, [4, 4, 2]);
    assert_eq!(rec.gfx_pipelines.len(), 1);
    assert!(rec.gfx_pipelines[0].1.logic_op_enable);
    assert_eq!(rec.gfx_pipelines[0].1.logic_op, aqueduct_gpu::Tier2LogicOp::Xor);
    let blend = rec.gfx_pipelines[0].1.blend.expect("blend state");
    assert_eq!(blend.color_src, aqueduct_gpu::Tier2BlendFactor::ConstantColor);
    assert_eq!(blend.color_dst, aqueduct_gpu::Tier2BlendFactor::OneMinusConstantAlpha);

    assert!(rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::UpdateBuffer
            && aqueduct_gpu::frame::UpdateBufferCmd::from_bytes(b)
                .is_ok_and(|c| c.offset == 16 && c.data.len() == 16)
    }));
    assert!(rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::ClearColorImage
            && aqueduct_gpu::frame::ClearColorImageCmd::from_bytes(b)
                .is_ok_and(|c| c.ranges.len() == 1 && c.ranges[0].level_count == 2 && c.ranges[0].layer_count == 1)
    }));
    assert!(rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::ClearDepthStencilImage
            && aqueduct_gpu::frame::ClearDepthStencilImageCmd::from_bytes(b)
                .is_ok_and(|c| c.aspect_mask == 6 && c.stencil == 0x3a)
    }));
    assert!(rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::SetBlendConstants
            && aqueduct_gpu::frame::SetBlendConstantsCmd::from_bytes(b)
                .is_ok_and(|c| c.constants == [0.1, 0.2, 0.3, 0.4])
    }));
    assert!(rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::DispatchBase
            && aqueduct_gpu::frame::DispatchBaseCmd::from_bytes(b)
                .is_ok_and(|c| [c.base_x, c.base_y, c.base_z] == [2, 1, 0] && [c.group_x, c.group_y, c.group_z] == [2, 2, 1])
    }));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::Dispatch));

    assert_eq!(rec.presents.len(), 1);
    assert_eq!(rec.presents[0].1, 99);
    // 1 user color image + 2 sc1 images (64x64) + 2 sc2 images (128x128) = 5 color images
    // (+ 1 ds_img = 6 total); all 5 color images destroyed cleanly via image_destroyed.
    assert_eq!(rec.images.len(), 6);
    assert_eq!(rec.destroyed_images.len(), 5);
}

#[test]
fn wave9b_caps_gating_rejects_unsupported_bc_and_multiview() {
    let sock_path = common::tmp_socket("rdna4_wave9b_gating");
    let _ = std::fs::remove_file(&sock_path);
    let _env_guard = common::EnvLock::set(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend_ops = Arc::clone(&ops);

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let conn = Connection::wrap(stream).expect("wrap socket");
        let backend = Arc::new(MockFullRdna4Backend::new_with_caps(backend_ops, 0));
        let _ = Session::new(conn, backend).run();
    });

    {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: icd_get_instance_proc_addr,
            })
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&inst_info, None) }.unwrap();
        let phys = unsafe { instance.enumerate_physical_devices() }.unwrap()[0];

        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.unwrap();
        for absent in [b"VK_KHR_multiview".as_slice(), b"VK_KHR_create_renderpass2".as_slice()] {
            assert!(!exts.iter().any(|e| {
                let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                name.to_bytes() == absent
            }));
        }

        let mut mv_props = vk::PhysicalDeviceMultiviewProperties::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut mv_props);
        unsafe { instance.get_physical_device_properties2(phys, &mut p2) };
        assert_eq!(mv_props.max_multiview_view_count, 0);
        assert_eq!(mv_props.max_multiview_instance_index, 0);

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut mv_feat = vk::PhysicalDeviceMultiviewFeatures::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v11)
            .push_next(&mut mv_feat);
        unsafe { instance.get_physical_device_features2(phys, &mut f2) };
        assert_eq!(f2.features.texture_compression_bc, vk::FALSE);
        assert_eq!(v11.multiview, vk::FALSE);
        assert_eq!(mv_feat.multiview, vk::FALSE);

        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];
        assert_eq!(
            unsafe {
                instance.create_device(
                    phys,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&q_info)
                        .enabled_features(&vk::PhysicalDeviceFeatures::default().texture_compression_bc(true)),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_FEATURE_NOT_PRESENT)
        );
        let mut bad_v11 = vk::PhysicalDeviceVulkan11Features::default().multiview(true);
        assert_eq!(
            unsafe {
                instance.create_device(
                    phys,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&q_info)
                        .push_next(&mut bad_v11),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_FEATURE_NOT_PRESENT)
        );
        assert_eq!(
            unsafe {
                instance.create_device(
                    phys,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&q_info)
                        .enabled_extension_names(&[c"VK_KHR_multiview".as_ptr()]),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_EXTENSION_NOT_PRESENT)
        );

        let device = unsafe {
            instance.create_device(phys, &vk::DeviceCreateInfo::default().queue_create_infos(&q_info), None)
        }
        .unwrap();
        assert_eq!(
            unsafe {
                device.create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::BC1_RGBA_UNORM_BLOCK)
                        .extent(vk::Extent3D { width: 8, height: 8, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)
        );
        let att = [vk::AttachmentDescription2::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)];
        let col_ref = [vk::AttachmentReference2::default()
            .attachment(0)
            .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let sub = [vk::SubpassDescription2::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&col_ref)
            .view_mask(0b11)];
        assert_eq!(
            unsafe {
                device.create_render_pass2(
                    &vk::RenderPassCreateInfo2::default()
                        .attachments(&att)
                        .subpasses(&sub),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_FEATURE_NOT_PRESENT)
        );

        unsafe {
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }
    srv.join().expect("server thread exits cleanly");
}

#[test]
fn wave9b_bc_multiview_subpass_input_attachment_and_events_wire_gate() {
    use std::ffi::c_void;

    let sock_path = common::tmp_socket("rdna4_wave9b_wire");
    let _ = std::fs::remove_file(&sock_path);
    let _env_guard = common::EnvLock::set(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    let backend_ops = Arc::clone(&ops);
    let wave9_caps = HandshakeResponse::CAPS_BC_FORMATS
        | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS
        | HandshakeResponse::CAPS_SHADER_I8_I16_DOT
        | HandshakeResponse::CAPS_EXTENDED_CMDS;

    let srv = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept client");
        let conn = Connection::wrap(stream).expect("wrap socket");
        let backend = Arc::new(MockFullRdna4Backend::new_with_caps(backend_ops, wave9_caps));
        let _ = Session::new(conn, backend).run();
    });

    {
        let entry = unsafe {
            ash::Entry::from_static_fn(ash::StaticFn {
                get_instance_proc_addr: icd_get_instance_proc_addr,
            })
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&inst_info, None) }.unwrap();
        let phys = unsafe { instance.enumerate_physical_devices() }.unwrap()[0];

        let exts = unsafe { instance.enumerate_device_extension_properties(phys) }.unwrap();
        for req in [b"VK_KHR_multiview".as_slice(), b"VK_KHR_create_renderpass2".as_slice()] {
            assert!(exts.iter().any(|e| {
                let name = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                name.to_bytes() == req
            }));
        }

        let mut mv_props = vk::PhysicalDeviceMultiviewProperties::default();
        let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut mv_props);
        unsafe { instance.get_physical_device_properties2(phys, &mut p2) };
        assert_eq!(mv_props.max_multiview_view_count, 6);
        assert_eq!(mv_props.max_multiview_instance_index, i32::MAX as u32);

        let mut v11 = vk::PhysicalDeviceVulkan11Features::default();
        let mut mv_feat = vk::PhysicalDeviceMultiviewFeatures::default();
        let mut f2 = vk::PhysicalDeviceFeatures2::default()
            .push_next(&mut v11)
            .push_next(&mut mv_feat);
        unsafe { instance.get_physical_device_features2(phys, &mut f2) };
        assert_eq!(f2.features.texture_compression_bc, vk::TRUE);
        assert_eq!(v11.multiview, vk::TRUE);
        assert_eq!(mv_feat.multiview, vk::TRUE);

        let bc_fp = unsafe {
            instance.get_physical_device_format_properties(phys, vk::Format::BC7_UNORM_BLOCK)
        };
        assert!(bc_fp.optimal_tiling_features.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE));
        assert!(!bc_fp.optimal_tiling_features.contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT));

        let q_prio = [1.0f32];
        let q_info = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&q_prio)];
        let en_exts = [c"VK_KHR_multiview".as_ptr(), c"VK_KHR_create_renderpass2".as_ptr(), c"VK_KHR_dynamic_rendering".as_ptr(), c"VK_KHR_synchronization2".as_ptr(), c"VK_KHR_push_descriptor".as_ptr()];
        let en_feats = vk::PhysicalDeviceFeatures::default().texture_compression_bc(true);
        let mut en_v11 = vk::PhysicalDeviceVulkan11Features::default().multiview(true);
        let mut en_v13 = vk::PhysicalDeviceVulkan13Features::default()
            .dynamic_rendering(true)
            .synchronization2(true);
        let device = unsafe {
            instance.create_device(
                phys,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&q_info)
                    .enabled_extension_names(&en_exts)
                    .enabled_features(&en_feats)
                    .push_next(&mut en_v11)
                    .push_next(&mut en_v13),
                None,
            )
        }
        .unwrap();
        let queue = unsafe { device.get_device_queue(0, 0) };

        // BC image creation & rejection of storage usage.
        let bc_img = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::BC1_RGBA_UNORM_BLOCK)
                    .extent(vk::Extent3D { width: 8, height: 8, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
                None,
            )
        }
        .unwrap();
        let bc_req = unsafe { device.get_image_memory_requirements(bc_img) };
        assert_eq!(bc_req.size, 4096);
        assert_eq!(bc_req.alignment, 256);
        assert_eq!(
            unsafe {
                device.create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::BC7_UNORM_BLOCK)
                        .extent(vk::Extent3D { width: 4, height: 4, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::STORAGE),
                    None,
                )
            }
            .err(),
            Some(vk::Result::ERROR_FORMAT_NOT_SUPPORTED)
        );

        // 3-layer multiview target + 2 subpass attachments.
        let mv_img = unsafe {
            device.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: 8, height: 8, depth: 1 })
                    .mip_levels(1)
                    .array_layers(3)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED),
                None,
            )
        }
        .unwrap();
        let mv_req = unsafe { device.get_image_memory_requirements(mv_img) };
        let mv_mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(mv_req.size),
                None,
            )
        }
        .unwrap();
        unsafe { device.bind_image_memory(mv_img, mv_mem, 0) }.unwrap();
        let mv_view = unsafe {
            device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(mv_img)
                    .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 3,
                    }),
                None,
            )
        }
        .unwrap();

        let make_att = |w: u32, h: u32| {
            let img = unsafe {
                device.create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(vk::Format::R8G8B8A8_UNORM)
                        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(
                            vk::ImageUsageFlags::COLOR_ATTACHMENT
                                | vk::ImageUsageFlags::INPUT_ATTACHMENT,
                        ),
                    None,
                )
            }
            .unwrap();
            let req = unsafe { device.get_image_memory_requirements(img) };
            let mem = unsafe {
                device.allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(req.size),
                    None,
                )
            }
            .unwrap();
            unsafe { device.bind_image_memory(img, mem, 0) }.unwrap();
            let view = unsafe {
                device.create_image_view(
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
            .unwrap();
            (img, mem, view)
        };
        let (sp_img0, sp_mem0, sp_view0) = make_att(8, 8);
        let (sp_img1, sp_mem1, sp_view1) = make_att(8, 8);

        // 2-subpass VkRenderPass2 + Framebuffer + InputAttachment descriptor write.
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
        let rp2 = unsafe {
            device.create_render_pass2(
                &vk::RenderPassCreateInfo2::default()
                    .attachments(&rp_atts)
                    .subpasses(&rp_subs),
                None,
            )
        }
        .unwrap();
        let fb_views = [sp_view0, sp_view1];
        let fb = unsafe {
            device.create_framebuffer(
                &vk::FramebufferCreateInfo::default()
                    .render_pass(rp2)
                    .attachments(&fb_views)
                    .width(8)
                    .height(8)
                    .layers(1),
                None,
            )
        }
        .unwrap();

        let dsl = unsafe {
            device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&[
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(0)
                        .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                ]),
                None,
            )
        }
        .unwrap();
        let pl = unsafe {
            device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[dsl]),
                None,
            )
        }
        .unwrap();
        let dp = unsafe {
            device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&[vk::DescriptorPoolSize::default()
                        .ty(vk::DescriptorType::INPUT_ATTACHMENT)
                        .descriptor_count(1)]),
                None,
            )
        }
        .unwrap();
        let ds = unsafe {
            device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(dp)
                    .set_layouts(&[dsl]),
            )
        }
        .unwrap()[0];
        let in_ii = [vk::DescriptorImageInfo::default()
            .image_view(sp_view0)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        unsafe {
            device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::INPUT_ATTACHMENT)
                    .image_info(&in_ii)],
                &[],
            );
        }

        let ev = unsafe { device.create_event(&vk::EventCreateInfo::default(), None) }.unwrap();
        assert_eq!(unsafe { device.get_event_status(ev) }, Ok(false));

        let cp = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(0)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .unwrap();
        let cb = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cp)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .unwrap()[0];

        unsafe {
            device
                .begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default())
                .unwrap();

            // Event set + wait.
            let mb = [vk::MemoryBarrier2::default()
                .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                .dst_stage_mask(vk::PipelineStageFlags2::ALL_GRAPHICS)];
            let dep = vk::DependencyInfo::default().memory_barriers(&mb);
            device.cmd_set_event2(cb, ev, &dep);
            device.cmd_wait_events2(cb, &[ev], std::slice::from_ref(&dep));

            // Multiview dynamic rendering viewMask = 0b101.
            let mv_att = [vk::RenderingAttachmentInfo::default()
                .image_view(mv_view)
                .image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .load_op(vk::AttachmentLoadOp::CLEAR)
                .store_op(vk::AttachmentStoreOp::STORE)];
            device.cmd_begin_rendering(
                cb,
                &vk::RenderingInfo::default()
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: 8, height: 8 },
                    })
                    .layer_count(1)
                    .view_mask(0b101)
                    .color_attachments(&mv_att),
            );
            device.cmd_draw(cb, 3, 1, 0, 0);
            device.cmd_end_rendering(cb);

            // 2-subpass VkRenderPass2 + INPUT_ATTACHMENT bind.
            let clears = [
                vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } },
                vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } },
            ];
            device.cmd_begin_render_pass2(
                cb,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(rp2)
                    .framebuffer(fb)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: 8, height: 8 },
                    })
                    .clear_values(&clears),
                &vk::SubpassBeginInfo::default().contents(vk::SubpassContents::INLINE),
            );
            device.cmd_draw(cb, 3, 1, 0, 0);
            device.cmd_next_subpass2(
                cb,
                &vk::SubpassBeginInfo::default().contents(vk::SubpassContents::INLINE),
                &vk::SubpassEndInfo::default(),
            );
            device.cmd_bind_descriptor_sets(cb, vk::PipelineBindPoint::GRAPHICS, pl, 0, &[ds], &[]);
            device.cmd_draw(cb, 3, 1, 0, 0);
            device.cmd_end_render_pass2(cb, &vk::SubpassEndInfo::default());
            device.end_command_buffer(cb).unwrap();
        }

        let cbs = [cb];
        let submits = [vk::SubmitInfo::default().command_buffers(&cbs)];
        unsafe { device.queue_submit(queue, &submits, vk::Fence::null()) }.unwrap();
        assert_eq!(unsafe { device.get_event_status(ev) }, Ok(true));

        // Reset event cleanly.
        unsafe {
            device.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty()).unwrap();
            device.begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default()).unwrap();
            device.cmd_reset_event2(cb, ev, vk::PipelineStageFlags2::ALL_COMMANDS);
            device.end_command_buffer(cb).unwrap();
            let cb_info = [vk::CommandBufferSubmitInfo::default().command_buffer(cb)];
            let sub2 = [vk::SubmitInfo2::default().command_buffer_infos(&cb_info)];
            device.queue_submit2(queue, &sub2, vk::Fence::null()).unwrap();
        }
        assert_eq!(unsafe { device.get_event_status(ev) }, Ok(false));

        unsafe {
            device.destroy_event(ev, None);
            device.destroy_command_pool(cp, None);
            device.destroy_descriptor_pool(dp, None);
            device.destroy_pipeline_layout(pl, None);
            device.destroy_descriptor_set_layout(dsl, None);
            device.destroy_framebuffer(fb, None);
            device.destroy_render_pass(rp2, None);
            device.destroy_image_view(mv_view, None);
            device.destroy_image(mv_img, None);
            device.free_memory(mv_mem, None);
            device.destroy_image_view(sp_view0, None);
            device.destroy_image(sp_img0, None);
            device.free_memory(sp_mem0, None);
            device.destroy_image_view(sp_view1, None);
            device.destroy_image(sp_img1, None);
            device.free_memory(sp_mem1, None);
            device.destroy_image(bc_img, None);
            let _ = std::ptr::null::<c_void>();
            device.destroy_device(None);
            instance.destroy_instance(None);
        }
    }

    srv.join().expect("server thread cleanly exits");

    let rec = ops.lock().unwrap();
    let mv_views: Vec<u32> = rec
        .frame_ops
        .iter()
        .filter_map(|(op, b)| {
            (*op == FrameOp::SetViewIndex)
                .then(|| aqueduct_gpu::frame::SetViewIndexCmd::from_bytes(b).ok())
                .flatten()
                .map(|c| c.view_index)
        })
        .collect();
    assert_eq!(mv_views, vec![0, 2], "viewMask=0b101 must replay views 0 and 2");

    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::SetEvent));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::WaitEvents));
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::ResetEvent));

    // Confirm subpass 2 bound INPUT_ATTACHMENT (descriptor_type == 10).
    let has_input_att = rec.frame_ops.iter().any(|(op, b)| {
        *op == FrameOp::BindDescriptors
            && aqueduct_gpu::frame::BindDescriptorsCmd::from_bytes(b)
                .is_ok_and(|cmd| cmd.writes.iter().any(|w| w.descriptor_type == 10 && w.image_id != 0))
    });
    assert!(has_input_att, "subpass 1 must bind VK_DESCRIPTOR_TYPE_INPUT_ATTACHMENT (10)");

    // Confirm multi-subpass emitted BeginRenderPass(att0) -> EndRenderPass -> PipelineBarrier -> BeginRenderPass(att1) -> EndRenderPass.
    let begin_rps: Vec<u32> = rec
        .frame_ops
        .iter()
        .filter_map(|(op, b)| {
            (*op == FrameOp::BeginRenderPass && b.len() >= 4)
                .then(|| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        })
        .collect();
    // 2 multiview passes + 2 subpasses = 4 BeginRenderPass ops with distinct subpass targets on subpass 0 vs 1.
    assert_eq!(begin_rps.len(), 4);
    assert_ne!(begin_rps[2], begin_rps[3]);
    assert!(rec.frame_ops.iter().any(|(op, _)| *op == FrameOp::PipelineBarrier));
}



