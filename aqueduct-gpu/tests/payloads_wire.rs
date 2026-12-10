//! Integration tests: payload structs roundtrip cleanly via postcard.
//!
//! Catches three common mistakes in wire-format work:
//! - struct fields in the wrong order on serialize vs deserialize
//! - non-Serialize/Deserialize types sneaking in
//! - silent breakage when adding/removing fields
//!
//! Add a new test here whenever a payload schema gains a field.

use aqueduct_gpu::{
    backends::{BackendId, GpuVendor},
    ids::{IdNamespace, ResourceId},
    payloads::*,
};

fn roundtrip<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let bytes = postcard::to_stdvec(value).expect("serialize");
    postcard::from_bytes(&bytes).expect("deserialize")
}

#[test]
fn handshake_payload_roundtrip() {
    let p = HandshakePayload {
        protocol_version: 1,
        client_kind: ClientKind::FrescodRenderer,
    };
    let r: HandshakePayload = roundtrip(&p);
    assert_eq!(r.protocol_version, 1);
    assert_eq!(r.client_kind, ClientKind::FrescodRenderer);
}

#[test]
fn handshake_response_roundtrip() {
    let p = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Apple, 4),
        caps: HandshakeResponse::CAPS_COMPUTE
            | HandshakeResponse::CAPS_SHARE_SURFACE
            | HandshakeResponse::CAPS_COMPOSITION,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 64,
        profile: None,
    };
    let r: HandshakeResponse = roundtrip(&p);
    assert_eq!(r.backend.vendor, GpuVendor::Apple);
    assert_eq!(r.backend.generation, 4);
    assert_eq!(r.caps, p.caps);
}

#[test]
fn memory_create_roundtrip() {
    let p = MemoryCreatePayload {
        region_id: ResourceId::new(IdNamespace::IcdRuntime, 0x42),
        size: 4096 * 1024,
        usage: MemoryUsage::ImageBacking,
    };
    let r: MemoryCreatePayload = roundtrip(&p);
    assert_eq!(r.region_id, p.region_id);
    assert_eq!(r.size, p.size);
    assert_eq!(r.usage, MemoryUsage::ImageBacking);
}

#[test]
fn memory_create_response_roundtrip() {
    let p = MemoryCreateResponse {
        region_id: ResourceId::new(IdNamespace::Builtin, 0x1),
        size: 16384,
        host_va_hint: 0xCAFE_0000,
        atrium_gpu_token: [0xAB; 32],
    };
    let r: MemoryCreateResponse = roundtrip(&p);
    assert_eq!(r.region_id, p.region_id);
    assert_eq!(r.atrium_gpu_token, p.atrium_gpu_token);
}

#[test]
fn image_create_roundtrip() {
    let p = ImageCreatePayload {
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x10),
        backing_region: ResourceId::new(IdNamespace::IcdRuntime, 0x11),
        region_offset: 0,
        format: 37, // VK_FORMAT_R8G8B8A8_UNORM
        width: 1280,
        height: 720,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x07,
        samples: 1,
    };
    let r: ImageCreatePayload = roundtrip(&p);
    assert_eq!(r.width, 1280);
    assert_eq!(r.height, 720);
    assert_eq!(r.image_id, p.image_id);
    assert_eq!(r.samples, 1);
}

#[test]
fn buffer_create_roundtrip() {
    let p = BufferCreatePayload {
        buffer_id: ResourceId::new(IdNamespace::IcdRuntime, 0x20),
        backing_region: ResourceId::new(IdNamespace::IcdRuntime, 0x21),
        region_offset: 256,
        size: 1024 * 1024,
        usage: 0x82,
    };
    let r: BufferCreatePayload = roundtrip(&p);
    assert_eq!(r.size, 1024 * 1024);
    assert_eq!(r.region_offset, 256);
}

#[test]
fn sampler_create_roundtrip() {
    let p = SamplerCreatePayload {
        sampler_id: ResourceId::new(IdNamespace::IcdRuntime, 0x30),
        min_filter: 1,
        mag_filter: 1,
        mip_filter: 0,
        address_modes: [0, 0, 0],
        max_anisotropy: 16.0,
        min_lod: 0.0,
        max_lod: 1000.0,
        compare_enable: 0,
        compare_op: 0,
        lod_bias: -0.5,
        border_color: 4,
        unnormalized_coords: 1,
        non_seamless_cube_map: true,
    };
    let r: SamplerCreatePayload = roundtrip(&p);
    assert_eq!(r.max_anisotropy, 16.0);
    assert_eq!(r.address_modes, [0, 0, 0]);
    assert_eq!(r.lod_bias, -0.5);
    assert_eq!(r.border_color, 4);
    assert_eq!(r.unnormalized_coords, 1);
    assert!(r.non_seamless_cube_map);
}

#[test]
fn shader_resolve_roundtrip_hit_and_miss() {
    let hash = [0x42; 32];
    let backend = BackendId::new(GpuVendor::AtriumGpu, 1);

    let req = ShaderResolvePayload {
        bytecode_hash: hash,
        kind: ShaderKind::SpirV,
        backend,
    };
    let req_back: ShaderResolvePayload = roundtrip(&req);
    assert_eq!(req_back.bytecode_hash, hash);
    assert_eq!(req_back.kind, ShaderKind::SpirV);

    let hit = ShaderResolveResponse {
        bytecode_hash: hash,
        status: ShaderResolveStatus::Hit,
        shader_id: Some(ResourceId::new(IdNamespace::IcdRuntime, 0x100)),
    };
    let hit_back: ShaderResolveResponse = roundtrip(&hit);
    assert_eq!(hit_back.status, ShaderResolveStatus::Hit);
    assert!(hit_back.shader_id.is_some());

    let miss = ShaderResolveResponse {
        bytecode_hash: hash,
        status: ShaderResolveStatus::Miss,
        shader_id: None,
    };
    let miss_back: ShaderResolveResponse = roundtrip(&miss);
    assert_eq!(miss_back.status, ShaderResolveStatus::Miss);
    assert!(miss_back.shader_id.is_none());
}

#[test]
fn shader_upload_roundtrip() {
    let p = ShaderUploadPayload {
        bytecode_hash: [0x55; 32],
        kind: ShaderKind::SpirV,
        backend: BackendId::new(GpuVendor::Apple, 4),
        bytecode: vec![0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE],
    };
    let r: ShaderUploadPayload = roundtrip(&p);
    assert_eq!(r.bytecode.len(), 8);
    assert_eq!(r.bytecode, p.bytecode);
}

#[test]
fn pipeline_create_roundtrip() {
    let p = PipelineCreatePayload {
        pipeline_id: ResourceId::new(IdNamespace::IcdRuntime, 0x200),
        kind: PipelineKind::Graphics,
        shaders: vec![
            ResourceId::new(IdNamespace::IcdRuntime, 0x100),
            ResourceId::new(IdNamespace::IcdRuntime, 0x101),
        ],
        state_blob: vec![0; 256],
    };
    let r: PipelineCreatePayload = roundtrip(&p);
    assert_eq!(r.kind, PipelineKind::Graphics);
    assert_eq!(r.shaders.len(), 2);
    assert_eq!(r.state_blob.len(), 256);
}

#[test]
fn submit_frame_roundtrip() {
    let mut command_buf = Vec::new();
    // hand-build a synthetic frame stream (one record)
    command_buf.extend_from_slice(&0x0040u16.to_le_bytes());  // FrameOp::Draw
    command_buf.push(0);
    command_buf.push(0);
    command_buf.extend_from_slice(&12u32.to_le_bytes());
    command_buf.extend_from_slice(&[0xAB, 0xCD, 0xEF, 0x12]);

    let p = SubmitFramePayload {
        fence_id: ResourceId::new(IdNamespace::IcdRuntime, 0x300),
        timeline: 42,
        command_buf,
    };
    let r: SubmitFramePayload = roundtrip(&p);
    assert_eq!(r.timeline, 42);
    assert_eq!(r.command_buf.len(), 12);
    assert_eq!(r.fence_id, p.fence_id);
}

#[test]
fn wait_fence_roundtrip() {
    let p = WaitFencePayload {
        fence_id: ResourceId::new(IdNamespace::IcdRuntime, 0x300),
        timeout_ns: 1_000_000_000,
    };
    let r: WaitFencePayload = roundtrip(&p);
    assert_eq!(r.timeout_ns, 1_000_000_000);

    let resp = WaitFenceResponse {
        fence_id: p.fence_id,
        signalled: true,
    };
    let resp_back: WaitFenceResponse = roundtrip(&resp);
    assert!(resp_back.signalled);
}

#[test]
fn share_surface_roundtrip() {
    let p = ShareSurfacePayload {
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x40),
        purpose: "vulkan game framebuffer".to_string(),
    };
    let r: ShareSurfacePayload = roundtrip(&p);
    assert_eq!(r.purpose, "vulkan game framebuffer");

    let resp = ShareSurfaceResponse {
        share_token: [0x99; 32],
    };
    let resp_back: ShareSurfaceResponse = roundtrip(&resp);
    assert_eq!(resp_back.share_token, [0x99; 32]);
}

#[test]
fn bundle_load_roundtrip() {
    let p = BundleLoadPayload {
        manifest_cas_hash: [0x77; 32],
        display_name: "particles@1.0".to_string(),
    };
    let r: BundleLoadPayload = roundtrip(&p);
    assert_eq!(r.display_name, "particles@1.0");
    assert_eq!(r.manifest_cas_hash, [0x77; 32]);

    let resp_ok = BundleLoadResponse {
        manifest_cas_hash: [0x77; 32],
        bundle_namespace: Some(0x5),
    };
    let resp_ok_back: BundleLoadResponse = roundtrip(&resp_ok);
    assert_eq!(resp_ok_back.bundle_namespace, Some(0x5));

    let resp_err = BundleLoadResponse {
        manifest_cas_hash: [0x77; 32],
        bundle_namespace: None,
    };
    let resp_err_back: BundleLoadResponse = roundtrip(&resp_err);
    assert_eq!(resp_err_back.bundle_namespace, None);
}

#[test]
fn async_events_roundtrip() {
    let fs = FenceSignaledEvent {
        fence_id: ResourceId::new(IdNamespace::IcdRuntime, 0x300),
        timeline: 100,
    };
    let _: FenceSignaledEvent = roundtrip(&fs);

    let dl = DeviceLostEvent {
        diagnostic: "host MoltenVK reported VK_ERROR_DEVICE_LOST".to_string(),
    };
    let dl_back: DeviceLostEvent = roundtrip(&dl);
    assert!(dl_back.diagnostic.contains("MoltenVK"));

    let ve = ValidationErrEvent {
        opcode: aqueduct_gpu::OP_GPU_IMAGE_CREATE,
        resource_id: Some(ResourceId::new(IdNamespace::IcdRuntime, 0x10)),
        diagnostic: "format 0x1234 unsupported on this backend".to_string(),
    };
    let ve_back: ValidationErrEvent = roundtrip(&ve);
    assert_eq!(ve_back.opcode, aqueduct_gpu::OP_GPU_IMAGE_CREATE);
    assert!(ve_back.resource_id.is_some());

    let ble = BundleLoadErrEvent {
        manifest_cas_hash: [0x77; 32],
        bundle_local_id: 0x42,
        diagnostic: "shader sha256:abc... not found in Tessera CAS".to_string(),
    };
    let ble_back: BundleLoadErrEvent = roundtrip(&ble);
    assert_eq!(ble_back.bundle_local_id, 0x42);
}

#[test]
fn bda_and_rt_payloads_roundtrip() {
    let bda = BufferDeviceAddressPayload {
        buffer_id: ResourceId::new(IdNamespace::IcdRuntime, 0x44),
    };
    assert_eq!(roundtrip(&bda), bda);
    let bda_resp = BufferDeviceAddressResponse { address: 0x1000_2000_3000 };
    assert_eq!(roundtrip(&bda_resp), bda_resp);

    let as_create = AsCreatePayload {
        as_id: ResourceId::new(IdNamespace::IcdRuntime, 0x50),
        buffer_id: ResourceId::new(IdNamespace::IcdRuntime, 0x44),
        offset: 256,
        size: 8192,
        kind: AccelerationStructureKind::BottomLevel,
        create_flags: 0,
    };
    assert_eq!(roundtrip(&as_create), as_create);
    let as_create_resp = AsCreateResponse {
        as_id: as_create.as_id,
        device_address: 0x2000_0000_0100,
    };
    assert_eq!(roundtrip(&as_create_resp), as_create_resp);
    let as_destroy = AsDestroyPayload { as_id: as_create.as_id };
    assert_eq!(roundtrip(&as_destroy), as_destroy);

    let as_sizes = AsBuildSizesPayload {
        kind: AccelerationStructureKind::TopLevel,
        build_flags: 0x04,
        build_type: 1,
        geometries: vec![AsBuildGeometryDesc {
            geometry_type: 2,
            flags: 1,
            max_primitive_count: 16,
            max_vertex: 0,
            vertex_format: 0,
            index_type: 1_000_165_000,
        }],
    };
    assert_eq!(roundtrip(&as_sizes), as_sizes);
    let as_sizes_resp = AsBuildSizesResponse {
        acceleration_structure_size: 16384,
        update_scratch_size: 4096,
        build_scratch_size: 8192,
    };
    assert_eq!(roundtrip(&as_sizes_resp), as_sizes_resp);

    let rt_pipe = RtPipelineCreatePayload {
        pipeline_id: ResourceId::new(IdNamespace::IcdRuntime, 0x60),
        flags: 0,
        stages: vec![RtShaderStageDesc {
            stage: 0x100,
            shader_id: ResourceId::new(IdNamespace::IcdRuntime, 0x61),
            entry_point: "main".to_string(),
            spec_overrides: vec![(0, 42)],
        }],
        groups: vec![RtShaderGroupDesc {
            group_type: 0,
            general_shader: 0,
            closest_hit_shader: u32::MAX,
            any_hit_shader: u32::MAX,
            intersection_shader: u32::MAX,
        }],
        max_ray_recursion_depth: 4,
        state_blob: vec![1, 2, 3],
        robust_buffer_access: true,
    };
    assert_eq!(roundtrip(&rt_pipe), rt_pipe);
    let rt_pipe_resp = RtPipelineCreateResponse {
        pipeline_id: rt_pipe.pipeline_id,
        ok: true,
        diagnostic: None,
    };
    assert_eq!(roundtrip(&rt_pipe_resp), rt_pipe_resp);

    let handles_req = RtShaderGroupHandlesPayload {
        pipeline_id: rt_pipe.pipeline_id,
        first_group: 0,
        group_count: 2,
    };
    assert_eq!(roundtrip(&handles_req), handles_req);
    let handles_resp = RtShaderGroupHandlesResponse {
        handles: vec![0xAB; 64],
        handle_size: 32,
        diagnostic: None,
    };
    assert_eq!(roundtrip(&handles_resp), handles_resp);

    let img_view = ImageViewCreatePayload {
        view_id: ResourceId::new(IdNamespace::IcdRuntime, 0x70),
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x10),
        view_type: WireImageViewType::Cube,
        format: 37,
        base_mip_level: 1,
        level_count: 3,
        base_array_layer: 0,
        layer_count: 6,
        components: [1, 4, 5, 6],
        aspect_mask: 1,
    };
    assert_eq!(roundtrip(&img_view), img_view);
    let img_view_3d = ImageViewCreatePayload {
        view_id: ResourceId::new(IdNamespace::IcdRuntime, 0x71),
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x10),
        view_type: WireImageViewType::Tex3D,
        format: 98,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
        components: [0; 4],
        aspect_mask: 0,
    };
    assert_eq!(roundtrip(&img_view_3d), img_view_3d);
    let img_view_destroy = ImageViewDestroyPayload {
        view_id: img_view.view_id,
    };
    assert_eq!(roundtrip(&img_view_destroy), img_view_destroy);
}

#[test]
fn wave6_capability_bits_and_query_pool_payloads_roundtrip() {
    assert_eq!(HandshakeResponse::CAPS_DESCRIPTOR_INDEXING, 1 << 16);
    assert_eq!(HandshakeResponse::CAPS_GPU_QUERIES, 1 << 17);
    assert_eq!(HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT, 1 << 18);

    let hs = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Amd, 0x1201),
        caps: HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
            | HandshakeResponse::CAPS_GPU_QUERIES
            | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 32,
        profile: None,
    };
    let hs_back: HandshakeResponse = roundtrip(&hs);
    assert_eq!(hs_back.caps, hs.caps);

    assert_eq!(QueryType::Occlusion as u8, 0);
    assert_eq!(QueryType::Timestamp as u8, 1);
    assert_eq!(MAX_QUERY_POOL_COUNT, 4096);

    let pool_id = ResourceId::new(IdNamespace::IcdRuntime, 0x80);
    let create_occ = QueryPoolCreatePayload {
        pool_id,
        query_type: QueryType::Occlusion,
        query_count: 16,
    };
    assert_eq!(roundtrip(&create_occ), create_occ);

    let create_ts = QueryPoolCreatePayload {
        pool_id: ResourceId::new(IdNamespace::IcdRuntime, 0x81),
        query_type: QueryType::Timestamp,
        query_count: MAX_QUERY_POOL_COUNT,
    };
    assert_eq!(roundtrip(&create_ts), create_ts);

    let destroy = QueryPoolDestroyPayload { pool_id };
    assert_eq!(roundtrip(&destroy), destroy);

    let reset = QueryPoolResetPayload {
        pool_id,
        first_query: 2,
        query_count: 6,
    };
    assert_eq!(roundtrip(&reset), reset);

    let results_req = QueryPoolResultsPayload {
        pool_id,
        first_query: 0,
        query_count: 4,
        flags: 0x05,
    };
    assert_eq!(roundtrip(&results_req), results_req);

    let results_ready = QueryPoolResultsResponse {
        ready: true,
        values: vec![10, 20, 30, 40],
        availability: vec![1, 1, 1, 1],
    };
    assert_eq!(roundtrip(&results_ready), results_ready);

    let results_pending = QueryPoolResultsResponse {
        ready: false,
        values: vec![0, 0],
        availability: vec![1, 0],
    };
    assert_eq!(roundtrip(&results_pending), results_pending);
}

#[test]
fn wave6_frame_ops_roundtrip_and_wire_layouts() {
    use aqueduct_gpu::{
        BeginQueryCmd, BindDescriptorArrayCmd, CopyQueryPoolResultsCmd, DescriptorWrite,
        DrawIndexedIndirectCountCmd, DrawIndirectCountCmd, EndQueryCmd, FrameBuilder,
        FrameDecoder, FrameOp, ResetQueryPoolCmd, WriteTimestampCmd,
    };

    assert_eq!(FrameOp::try_from(0x0070), Ok(FrameOp::PipelineBarrier));
    assert_eq!(FrameOp::try_from(0x0024), Ok(FrameOp::BindDescriptorArray));
    assert_eq!(FrameOp::try_from(0x0044), Ok(FrameOp::DrawIndirectCount));
    assert_eq!(FrameOp::try_from(0x0045), Ok(FrameOp::DrawIndexedIndirectCount));
    assert_eq!(FrameOp::try_from(0x00B0), Ok(FrameOp::ResetQueryPool));
    assert_eq!(FrameOp::try_from(0x00B1), Ok(FrameOp::WriteTimestamp));
    assert_eq!(FrameOp::try_from(0x00B2), Ok(FrameOp::BeginQuery));
    assert_eq!(FrameOp::try_from(0x00B3), Ok(FrameOp::EndQuery));
    assert_eq!(FrameOp::try_from(0x00B4), Ok(FrameOp::CopyQueryPoolResults));

    let reset_cmd = ResetQueryPoolCmd { pool_id: 11, first_query: 2, query_count: 8 };
    let ts_cmd = WriteTimestampCmd { pool_id: 12, query: 3, stage: 0x2000 };
    let begin_cmd = BeginQueryCmd { pool_id: 11, query: 2, flags: 1 };
    let end_cmd = EndQueryCmd { pool_id: 11, query: 2 };
    let copy_cmd = CopyQueryPoolResultsCmd {
        pool_id: 11,
        first_query: 0,
        query_count: 4,
        dst_buffer_id: 77,
        dst_offset: 256,
        stride: 16,
        flags: 0x03,
    };
    let draw_ic = DrawIndirectCountCmd {
        buffer_id: 50,
        offset: 0x100,
        count_buffer_id: 51,
        count_offset: 0x40,
        max_draw_count: 64,
        stride: 16,
    };
    let draw_iic = DrawIndexedIndirectCountCmd {
        buffer_id: 52,
        offset: 0x200,
        count_buffer_id: 53,
        count_offset: 0x80,
        max_draw_count: 128,
        stride: 20,
    };
    let bind_arr = BindDescriptorArrayCmd {
        set: 1,
        binding: 3,
        first_array_element: 4,
        entries: vec![
            DescriptorWrite::sampled_image(3, 100),
            DescriptorWrite::combined_image_sampler(3, 101, 200),
            DescriptorWrite::storage_buffer(3, 300, 64, 1024),
        ],
    };

    assert_eq!(reset_cmd.to_bytes().len(), 12);
    assert_eq!(ts_cmd.to_bytes().len(), 12);
    assert_eq!(begin_cmd.to_bytes().len(), 12);
    assert_eq!(end_cmd.to_bytes().len(), 8);
    assert_eq!(copy_cmd.to_bytes().len(), 36);
    assert_eq!(draw_ic.to_bytes().len(), 32);
    assert_eq!(draw_iic.to_bytes().len(), 32);
    assert_eq!(bind_arr.to_bytes().len(), 16 + 3 * DescriptorWrite::SIZE);

    let mut fb = FrameBuilder::new(4096);
    fb.push_reset_query_pool(reset_cmd).unwrap();
    fb.push_write_timestamp(ts_cmd).unwrap();
    fb.push_begin_query(begin_cmd).unwrap();
    fb.push_end_query(end_cmd).unwrap();
    fb.push_copy_query_pool_results(copy_cmd).unwrap();
    fb.push_draw_indirect_count(draw_ic).unwrap();
    fb.push_draw_indexed_indirect_count(draw_iic).unwrap();
    fb.push_bind_descriptor_array(&bind_arr).unwrap();

    let buf = fb.into_buf();
    let mut dec = FrameDecoder::new(&buf);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ResetQueryPool);
    assert_eq!(ResetQueryPoolCmd::from_bytes(body).unwrap(), reset_cmd);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::WriteTimestamp);
    assert_eq!(WriteTimestampCmd::from_bytes(body).unwrap(), ts_cmd);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::BeginQuery);
    assert_eq!(BeginQueryCmd::from_bytes(body).unwrap(), begin_cmd);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::EndQuery);
    assert_eq!(EndQueryCmd::from_bytes(body).unwrap(), end_cmd);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::CopyQueryPoolResults);
    assert_eq!(CopyQueryPoolResultsCmd::from_bytes(body).unwrap(), copy_cmd);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::DrawIndirectCount);
    assert_eq!(DrawIndirectCountCmd::from_bytes(body).unwrap(), draw_ic);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::DrawIndexedIndirectCount);
    assert_eq!(DrawIndexedIndirectCountCmd::from_bytes(body).unwrap(), draw_iic);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::BindDescriptorArray);
    assert_eq!(BindDescriptorArrayCmd::from_bytes(body).unwrap(), bind_arr);

    assert!(dec.next().unwrap().is_none());
}

#[test]
fn wave6_hostile_truncated_and_overflow_wire_decode() {
    use aqueduct_gpu::{
        BeginQueryCmd, BindDescriptorArrayCmd, CopyQueryPoolResultsCmd, DescriptorWrite,
        DrawIndexedIndirectCountCmd, DrawIndirectCountCmd, EndQueryCmd, FrameBodyError,
        FrameBuilder, FrameDecodeError, FrameOp, ResetQueryPoolCmd, WriteTimestampCmd,
        MAX_DESCRIPTOR_ARRAY_WRITES,
    };

    // Unknown opcodes must fail TryFrom.
    assert_eq!(FrameOp::try_from(0x00B5), Err(0x00B5));
    assert_eq!(FrameOp::try_from(0x0025), Err(0x0025));

    // Truncated and oversized fixed-size bodies must return WrongLength.
    assert!(matches!(
        ResetQueryPoolCmd::from_bytes(&[0u8; 11]),
        Err(FrameBodyError::WrongLength { op: "ResetQueryPool", expected: 12, got: 11 })
    ));
    assert!(matches!(
        ResetQueryPoolCmd::from_bytes(&[0u8; 13]),
        Err(FrameBodyError::WrongLength { op: "ResetQueryPool", expected: 12, got: 13 })
    ));
    assert!(matches!(
        WriteTimestampCmd::from_bytes(&[0u8; 8]),
        Err(FrameBodyError::WrongLength { op: "WriteTimestamp", expected: 12, got: 8 })
    ));
    assert!(matches!(
        BeginQueryCmd::from_bytes(&[0u8; 10]),
        Err(FrameBodyError::WrongLength { op: "BeginQuery", expected: 12, got: 10 })
    ));
    assert!(matches!(
        EndQueryCmd::from_bytes(&[0u8; 4]),
        Err(FrameBodyError::WrongLength { op: "EndQuery", expected: 8, got: 4 })
    ));
    assert!(matches!(
        EndQueryCmd::from_bytes(&[0u8; 12]),
        Err(FrameBodyError::WrongLength { op: "EndQuery", expected: 8, got: 12 })
    ));
    assert!(matches!(
        CopyQueryPoolResultsCmd::from_bytes(&[0u8; 35]),
        Err(FrameBodyError::WrongLength { op: "CopyQueryPoolResults", expected: 36, got: 35 })
    ));
    assert!(matches!(
        DrawIndirectCountCmd::from_bytes(&[0u8; 31]),
        Err(FrameBodyError::WrongLength { op: "DrawIndirectCount", expected: 32, got: 31 })
    ));
    assert!(matches!(
        DrawIndexedIndirectCountCmd::from_bytes(&[0u8; 33]),
        Err(FrameBodyError::WrongLength { op: "DrawIndexedIndirectCount", expected: 32, got: 33 })
    ));

    // BindDescriptorArray truncated header.
    assert!(matches!(
        BindDescriptorArrayCmd::from_bytes(&[0u8; 15]),
        Err(FrameBodyError::WrongLength { op: "BindDescriptorArray", expected: 16, got: 15 })
    ));

    // BindDescriptorArray exceeding MAX_DESCRIPTOR_ARRAY_WRITES.
    let mut over_count = [0u8; 16];
    over_count[12..16].copy_from_slice(&((MAX_DESCRIPTOR_ARRAY_WRITES as u32) + 1).to_le_bytes());
    assert!(matches!(
        BindDescriptorArrayCmd::from_bytes(&over_count),
        Err(FrameBodyError::CountTooLarge {
            op: "BindDescriptorArray",
            count: 1025,
            max: 1024,
        })
    ));

    // BindDescriptorArray hostile u32::MAX count (overflow guard).
    let mut max_count = [0u8; 16];
    max_count[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        BindDescriptorArrayCmd::from_bytes(&max_count),
        Err(FrameBodyError::CountTooLarge { op: "BindDescriptorArray", max: 1024, .. })
    ));

    // BindDescriptorArray declared count=2 but only 1 entry in payload.
    let mut mismatch = vec![0u8; 16 + DescriptorWrite::SIZE];
    mismatch[12..16].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        BindDescriptorArrayCmd::from_bytes(&mismatch),
        Err(FrameBodyError::WrongLength { op: "BindDescriptorArray", expected: 88, got: 52 })
    ));

    // FrameBuilder rejects oversized descriptor array writes upfront.
    let too_many = BindDescriptorArrayCmd {
        set: 0,
        binding: 0,
        first_array_element: 0,
        entries: vec![DescriptorWrite::default(); MAX_DESCRIPTOR_ARRAY_WRITES + 1],
    };
    let mut fb = FrameBuilder::new(1 << 20);
    assert!(matches!(
        fb.push_bind_descriptor_array(&too_many),
        Err(FrameDecodeError::InvalidLength { .. })
    ));
}

#[test]
fn wave7_capability_bits_and_image_samples_roundtrip() {
    assert_eq!(HandshakeResponse::CAPS_MSAA_4X, 1 << 19);
    assert_eq!(HandshakeResponse::CAPS_TIMELINE_SEMAPHORE, 1 << 20);
    assert_eq!(HandshakeResponse::CAPS_SHADER_I64_F16, 1 << 21);

    let hs = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Amd, 0x1201),
        caps: HandshakeResponse::CAPS_MSAA_4X
            | HandshakeResponse::CAPS_TIMELINE_SEMAPHORE
            | HandshakeResponse::CAPS_SHADER_I64_F16,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 32,
        profile: None,
    };
    let hs_back: HandshakeResponse = roundtrip(&hs);
    assert_eq!(hs_back.caps, hs.caps);

    for samples in [1u32, 4u32] {
        let img = ImageCreatePayload {
            image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x90 + samples),
            backing_region: ResourceId::new(IdNamespace::IcdRuntime, 0x91),
            region_offset: 4096,
            format: 37,
            width: 1920,
            height: 1080,
            depth: 1,
            mip_levels: 1,
            array_layers: 2,
            usage: 0x17,
            samples,
        };
        let back: ImageCreatePayload = roundtrip(&img);
        assert_eq!(back, img);
        assert_eq!(back.samples, samples);
    }
}

#[test]
fn wave7_resolve_image_roundtrip_and_wire_layout() {
    use aqueduct_gpu::{
        FrameBuilder, FrameDecoder, FrameOp, ResolveImageCmd, ResolveImageRegion,
        MAX_RESOLVE_REGIONS,
    };

    assert_eq!(FrameOp::ResolveImage.as_u16(), 0x0067);
    assert_eq!(u16::from(FrameOp::ResolveImage), 0x0067);
    assert_eq!(FrameOp::from_u16(0x0067), Some(FrameOp::ResolveImage));
    assert_eq!(FrameOp::try_from(0x0067), Ok(FrameOp::ResolveImage));
    assert!(FrameOp::ResolveImage.valid_for_frame());
    assert_eq!(MAX_RESOLVE_REGIONS, 64);
    assert_eq!(ResolveImageRegion::SIZE, 36);
    assert_eq!(ResolveImageCmd::HEADER_SIZE, 12);

    let region = ResolveImageRegion {
        src_x: -4,
        src_y: -8,
        dst_x: 16,
        dst_y: 32,
        width: 640,
        height: 480,
        src_layer: 1,
        dst_layer: 2,
        layer_count: 3,
    };
    let rbytes = region.to_bytes();
    assert_eq!(&rbytes[0..4], &(-4i32).to_le_bytes());
    assert_eq!(&rbytes[4..8], &(-8i32).to_le_bytes());
    assert_eq!(&rbytes[8..12], &16i32.to_le_bytes());
    assert_eq!(&rbytes[12..16], &32i32.to_le_bytes());
    assert_eq!(&rbytes[16..20], &640u32.to_le_bytes());
    assert_eq!(&rbytes[20..24], &480u32.to_le_bytes());
    assert_eq!(&rbytes[24..28], &1u32.to_le_bytes());
    assert_eq!(&rbytes[28..32], &2u32.to_le_bytes());
    assert_eq!(&rbytes[32..36], &3u32.to_le_bytes());
    assert_eq!(ResolveImageRegion::from_bytes(&rbytes).unwrap(), region);

    let cmd1 = ResolveImageCmd {
        src_image_id: 100,
        dst_image_id: 200,
        regions: vec![region],
    };
    assert_eq!(cmd1.to_bytes().len(), 12 + 36);

    let regions_max: Vec<ResolveImageRegion> = (0..MAX_RESOLVE_REGIONS as u32)
        .map(|i| ResolveImageRegion {
            src_x: i as i32,
            src_y: (i * 2) as i32,
            dst_x: (i * 3) as i32,
            dst_y: (i * 4) as i32,
            width: 16 + i,
            height: 32 + i,
            src_layer: i % 4,
            dst_layer: (i + 1) % 4,
            layer_count: 1,
        })
        .collect();
    let cmd_max = ResolveImageCmd {
        src_image_id: 300,
        dst_image_id: 400,
        regions: regions_max,
    };
    assert_eq!(cmd_max.to_bytes().len(), 12 + MAX_RESOLVE_REGIONS * 36);

    let mut fb = FrameBuilder::new(8192);
    fb.push_resolve_image(&cmd1).unwrap();
    fb.push_resolve_image(&cmd_max).unwrap();
    let buf = fb.into_buf();

    let mut dec = FrameDecoder::new(&buf);
    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ResolveImage);
    assert_eq!(ResolveImageCmd::from_bytes(body).unwrap(), cmd1);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ResolveImage);
    assert_eq!(ResolveImageCmd::from_bytes(body).unwrap(), cmd_max);

    assert!(dec.next().unwrap().is_none());
}

#[test]
fn wave7_resolve_image_hostile_truncated_and_overflow_wire_decode() {
    use aqueduct_gpu::{
        FrameBodyError, FrameBuilder, FrameDecodeError, FrameOp, ResolveImageCmd,
        ResolveImageRegion, MAX_RESOLVE_REGIONS,
    };

    assert_eq!(FrameOp::try_from(0x006B), Err(0x006B));

    // ResolveImageRegion truncated / oversized.
    assert!(matches!(
        ResolveImageRegion::from_bytes(&[0u8; 35]),
        Err(FrameBodyError::WrongLength { op: "ResolveImageRegion", expected: 36, got: 35 })
    ));
    assert!(matches!(
        ResolveImageRegion::from_bytes(&[0u8; 37]),
        Err(FrameBodyError::WrongLength { op: "ResolveImageRegion", expected: 36, got: 37 })
    ));

    // ResolveImageCmd truncated header.
    assert!(matches!(
        ResolveImageCmd::from_bytes(&[]),
        Err(FrameBodyError::WrongLength { op: "ResolveImage", expected: 12, got: 0 })
    ));
    assert!(matches!(
        ResolveImageCmd::from_bytes(&[0u8; 11]),
        Err(FrameBodyError::WrongLength { op: "ResolveImage", expected: 12, got: 11 })
    ));

    // Zero region count is rejected.
    let zero_count = [0u8; 12];
    assert!(matches!(
        ResolveImageCmd::from_bytes(&zero_count),
        Err(FrameBodyError::CountZero { op: "ResolveImage" })
    ));

    // Exceeding MAX_RESOLVE_REGIONS (64) is rejected.
    let mut over_count = [0u8; 12];
    over_count[8..12].copy_from_slice(&((MAX_RESOLVE_REGIONS as u32) + 1).to_le_bytes());
    assert!(matches!(
        ResolveImageCmd::from_bytes(&over_count),
        Err(FrameBodyError::CountTooLarge {
            op: "ResolveImage",
            count: 65,
            max: 64,
        })
    ));

    // Hostile u32::MAX region count (overflow guard).
    let mut max_count = [0u8; 12];
    max_count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ResolveImageCmd::from_bytes(&max_count),
        Err(FrameBodyError::CountTooLarge {
            op: "ResolveImage",
            max: 64,
            ..
        })
    ));

    // Declared region_count=2 with only 1 region present.
    let mut short_body = vec![0u8; 12 + ResolveImageRegion::SIZE];
    short_body[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        ResolveImageCmd::from_bytes(&short_body),
        Err(FrameBodyError::WrongLength {
            op: "ResolveImage",
            expected: 84,
            got: 48,
        })
    ));

    // Trailing extra byte after valid 1-region body.
    let mut trailing_body = vec![0u8; 12 + ResolveImageRegion::SIZE + 1];
    trailing_body[8..12].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ResolveImageCmd::from_bytes(&trailing_body),
        Err(FrameBodyError::WrongLength {
            op: "ResolveImage",
            expected: 48,
            got: 49,
        })
    ));

    // FrameBuilder rejects empty or oversized region vectors upfront.
    let mut fb = FrameBuilder::new(1 << 20);
    let empty_cmd = ResolveImageCmd {
        src_image_id: 1,
        dst_image_id: 2,
        regions: Vec::new(),
    };
    assert!(matches!(
        fb.push_resolve_image(&empty_cmd),
        Err(FrameDecodeError::InvalidLength { length: 0, .. })
    ));

    let region = ResolveImageRegion {
        src_x: 0,
        src_y: 0,
        dst_x: 0,
        dst_y: 0,
        width: 16,
        height: 16,
        src_layer: 0,
        dst_layer: 0,
        layer_count: 1,
    };
    let too_many_cmd = ResolveImageCmd {
        src_image_id: 1,
        dst_image_id: 2,
        regions: vec![region; MAX_RESOLVE_REGIONS + 1],
    };
    assert!(matches!(
        fb.push_resolve_image(&too_many_cmd),
        Err(FrameDecodeError::InvalidLength { length: 65, .. })
    ));
}

#[test]
fn wave8a_capability_bits_and_frame_ops_roundtrip() {
    use aqueduct_gpu::{
        ClearColorImageCmd, ClearDepthStencilImageCmd, DispatchBaseCmd, FrameBuilder,
        FrameDecoder, FrameOp, ImageSubresourceRangeWire, SetBlendConstantsCmd, UpdateBufferCmd,
        MAX_CLEAR_RANGES, MAX_UPDATE_BUFFER_BYTES,
    };

    assert_eq!(HandshakeResponse::CAPS_SHADER_I8_I16_DOT, 1 << 22);
    assert_eq!(HandshakeResponse::CAPS_EXTENDED_CMDS, 1 << 23);

    let hs = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Amd, 0x1201),
        caps: HandshakeResponse::CAPS_SHADER_I8_I16_DOT
            | HandshakeResponse::CAPS_EXTENDED_CMDS,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 32,
        profile: None,
    };
    let hs_back: HandshakeResponse = roundtrip(&hs);
    assert_eq!(hs_back.caps, hs.caps);

    for (raw, expected) in [
        (0x0052u16, FrameOp::DispatchBase),
        (0x0068u16, FrameOp::ClearColorImage),
        (0x0069u16, FrameOp::ClearDepthStencilImage),
        (0x006Au16, FrameOp::UpdateBuffer),
        (0x0088u16, FrameOp::SetBlendConstants),
    ] {
        assert_eq!(expected.as_u16(), raw);
        assert_eq!(u16::from(expected), raw);
        assert_eq!(FrameOp::from_u16(raw), Some(expected));
        assert_eq!(FrameOp::try_from(raw), Ok(expected));
        assert!(expected.valid_for_frame());
    }

    assert_eq!(MAX_CLEAR_RANGES, 32);
    assert_eq!(MAX_UPDATE_BUFFER_BYTES, 65_536);
    assert_eq!(DispatchBaseCmd::SIZE, 24);
    assert_eq!(ImageSubresourceRangeWire::SIZE, 20);
    assert_eq!(SetBlendConstantsCmd::SIZE, 16);

    let dispatch_base = DispatchBaseCmd {
        base_x: 1,
        base_y: 2,
        base_z: 3,
        group_x: 4,
        group_y: 5,
        group_z: 6,
    };
    assert_eq!(dispatch_base.to_bytes().len(), 24);

    let range = ImageSubresourceRangeWire {
        aspect_mask: 1,
        base_mip_level: 0,
        level_count: 4,
        base_array_layer: 1,
        layer_count: 2,
    };
    assert_eq!(range.to_bytes().len(), 20);
    assert_eq!(ImageSubresourceRangeWire::from_bytes(&range.to_bytes()).unwrap(), range);

    let clear_color = ClearColorImageCmd {
        image_id: 101,
        clear_words: [0x3F80_0000, 0, 0, 0x3F80_0000],
        ranges: vec![range; MAX_CLEAR_RANGES],
    };
    assert_eq!(clear_color.to_bytes().len(), 24 + MAX_CLEAR_RANGES * 20);

    let clear_ds = ClearDepthStencilImageCmd {
        image_id: 102,
        depth: 0.5,
        stencil: 0xAA,
        aspect_mask: 0x06,
        ranges: vec![range],
    };
    assert_eq!(clear_ds.to_bytes().len(), 20 + 20);

    let update_buf = UpdateBufferCmd {
        buffer_id: 202,
        offset: 64,
        data: vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04],
    };
    assert_eq!(update_buf.to_bytes().len(), 16 + 8);

    let update_buf_max = UpdateBufferCmd {
        buffer_id: 203,
        offset: 0,
        data: vec![0x5A; MAX_UPDATE_BUFFER_BYTES],
    };
    assert_eq!(update_buf_max.to_bytes().len(), 16 + MAX_UPDATE_BUFFER_BYTES);

    let blend_consts = SetBlendConstantsCmd {
        constants: [0.25, 0.5, 0.75, 1.0],
    };
    assert_eq!(blend_consts.to_bytes().len(), 16);

    let mut fb = FrameBuilder::new(256 * 1024);
    fb.push_dispatch_base(dispatch_base).unwrap();
    fb.push_clear_color_image(&clear_color).unwrap();
    fb.push_clear_depth_stencil_image(&clear_ds).unwrap();
    fb.push_update_buffer(&update_buf).unwrap();
    fb.push_update_buffer(&update_buf_max).unwrap();
    fb.push_set_blend_constants(blend_consts).unwrap();

    let buf = fb.into_buf();
    let mut dec = FrameDecoder::new(&buf);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::DispatchBase);
    assert_eq!(DispatchBaseCmd::from_bytes(body).unwrap(), dispatch_base);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ClearColorImage);
    assert_eq!(ClearColorImageCmd::from_bytes(body).unwrap(), clear_color);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ClearDepthStencilImage);
    assert_eq!(ClearDepthStencilImageCmd::from_bytes(body).unwrap(), clear_ds);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::UpdateBuffer);
    assert_eq!(UpdateBufferCmd::from_bytes(body).unwrap(), update_buf);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::UpdateBuffer);
    assert_eq!(UpdateBufferCmd::from_bytes(body).unwrap(), update_buf_max);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::SetBlendConstants);
    assert_eq!(SetBlendConstantsCmd::from_bytes(body).unwrap(), blend_consts);

    assert!(dec.next().unwrap().is_none());
}

#[test]
fn wave8a_hostile_truncated_oversized_unaligned_and_nonfinite_decode() {
    use aqueduct_gpu::{
        ClearColorImageCmd, ClearDepthStencilImageCmd, DispatchBaseCmd, FrameBodyError,
        FrameBuilder, FrameDecodeError, ImageSubresourceRangeWire, SetBlendConstantsCmd,
        UpdateBufferCmd, MAX_CLEAR_RANGES, MAX_UPDATE_BUFFER_BYTES,
    };

    // Fixed-size structs reject truncated and oversized slices.
    assert!(matches!(
        DispatchBaseCmd::from_bytes(&[0u8; 23]),
        Err(FrameBodyError::WrongLength { op: "DispatchBase", expected: 24, got: 23 })
    ));
    assert!(matches!(
        DispatchBaseCmd::from_bytes(&[0u8; 25]),
        Err(FrameBodyError::WrongLength { op: "DispatchBase", expected: 24, got: 25 })
    ));
    assert!(matches!(
        ImageSubresourceRangeWire::from_bytes(&[0u8; 19]),
        Err(FrameBodyError::WrongLength { op: "ImageSubresourceRangeWire", expected: 20, got: 19 })
    ));
    assert!(matches!(
        ImageSubresourceRangeWire::from_bytes(&[0u8; 21]),
        Err(FrameBodyError::WrongLength { op: "ImageSubresourceRangeWire", expected: 20, got: 21 })
    ));
    assert!(matches!(
        SetBlendConstantsCmd::from_bytes(&[0u8; 15]),
        Err(FrameBodyError::WrongLength { op: "SetBlendConstants", expected: 16, got: 15 })
    ));
    assert!(matches!(
        SetBlendConstantsCmd::from_bytes(&[0u8; 17]),
        Err(FrameBodyError::WrongLength { op: "SetBlendConstants", expected: 16, got: 17 })
    ));

    // ClearColorImage hostile cases: short header, zero ranges, > MAX_CLEAR_RANGES, u32::MAX, truncated, trailing.
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&[0u8; 23]),
        Err(FrameBodyError::WrongLength { op: "ClearColorImage", expected: 24, got: 23 })
    ));
    let mut cc_zero = [0u8; 24];
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&cc_zero),
        Err(FrameBodyError::CountZero { op: "ClearColorImage" })
    ));
    cc_zero[20..24].copy_from_slice(&((MAX_CLEAR_RANGES as u32) + 1).to_le_bytes());
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&cc_zero),
        Err(FrameBodyError::CountTooLarge { op: "ClearColorImage", count: 33, max: 32 })
    ));
    cc_zero[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&cc_zero),
        Err(FrameBodyError::CountTooLarge { op: "ClearColorImage", max: 32, .. })
    ));
    let mut cc_short = vec![0u8; 24 + 19];
    cc_short[20..24].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&cc_short),
        Err(FrameBodyError::WrongLength { op: "ClearColorImage", expected: 44, got: 43 })
    ));
    let mut cc_trailing = vec![0u8; 24 + 21];
    cc_trailing[20..24].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ClearColorImageCmd::from_bytes(&cc_trailing),
        Err(FrameBodyError::WrongLength { op: "ClearColorImage", expected: 44, got: 45 })
    ));

    // ClearDepthStencilImage hostile cases: short header, NaN/Inf depth, zero/oversized ranges, truncated/trailing.
    assert!(matches!(
        ClearDepthStencilImageCmd::from_bytes(&[0u8; 19]),
        Err(FrameBodyError::WrongLength { op: "ClearDepthStencilImage", expected: 20, got: 19 })
    ));
    for bad_depth in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut cds_bad_float = vec![0u8; 20 + 20];
        cds_bad_float[4..8].copy_from_slice(&bad_depth.to_le_bytes());
        cds_bad_float[16..20].copy_from_slice(&1u32.to_le_bytes());
        assert!(matches!(
            ClearDepthStencilImageCmd::from_bytes(&cds_bad_float),
            Err(FrameBodyError::InvalidFloat { op: "ClearDepthStencilImage" })
        ));
    }
    let mut cds_zero = [0u8; 20];
    cds_zero[4..8].copy_from_slice(&1.0f32.to_le_bytes());
    assert!(matches!(
        ClearDepthStencilImageCmd::from_bytes(&cds_zero),
        Err(FrameBodyError::CountZero { op: "ClearDepthStencilImage" })
    ));
    cds_zero[16..20].copy_from_slice(&((MAX_CLEAR_RANGES as u32) + 1).to_le_bytes());
    assert!(matches!(
        ClearDepthStencilImageCmd::from_bytes(&cds_zero),
        Err(FrameBodyError::CountTooLarge { op: "ClearDepthStencilImage", count: 33, max: 32 })
    ));
    let mut cds_short = vec![0u8; 20 + 19];
    cds_short[4..8].copy_from_slice(&1.0f32.to_le_bytes());
    cds_short[16..20].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ClearDepthStencilImageCmd::from_bytes(&cds_short),
        Err(FrameBodyError::WrongLength { op: "ClearDepthStencilImage", expected: 40, got: 39 })
    ));
    let mut cds_trailing = vec![0u8; 20 + 21];
    cds_trailing[4..8].copy_from_slice(&1.0f32.to_le_bytes());
    cds_trailing[16..20].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        ClearDepthStencilImageCmd::from_bytes(&cds_trailing),
        Err(FrameBodyError::WrongLength { op: "ClearDepthStencilImage", expected: 40, got: 41 })
    ));

    // UpdateBuffer hostile cases: short header, unaligned offset, empty data, unaligned size, > MAX, mismatch len.
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&[0u8; 15]),
        Err(FrameBodyError::WrongLength { op: "UpdateBuffer", expected: 16, got: 15 })
    ));
    let mut ub_bad_off = vec![0u8; 20];
    ub_bad_off[4..12].copy_from_slice(&2u64.to_le_bytes());
    ub_bad_off[12..16].copy_from_slice(&4u32.to_le_bytes());
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_bad_off),
        Err(FrameBodyError::Unaligned { op: "UpdateBuffer", field: "offset", align: 4 })
    ));
    let ub_zero = [0u8; 16];
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_zero),
        Err(FrameBodyError::CountZero { op: "UpdateBuffer" })
    ));
    let mut ub_over = [0u8; 16];
    ub_over[12..16].copy_from_slice(&((MAX_UPDATE_BUFFER_BYTES as u32) + 4).to_le_bytes());
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_over),
        Err(FrameBodyError::CountTooLarge { op: "UpdateBuffer", count: 65_540, max: 65_536 })
    ));
    let mut ub_unaligned_size = vec![0u8; 16 + 6];
    ub_unaligned_size[12..16].copy_from_slice(&6u32.to_le_bytes());
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_unaligned_size),
        Err(FrameBodyError::Unaligned { op: "UpdateBuffer", field: "size", align: 4 })
    ));
    let mut ub_truncated = vec![0u8; 16 + 4];
    ub_truncated[12..16].copy_from_slice(&8u32.to_le_bytes());
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_truncated),
        Err(FrameBodyError::WrongLength { op: "UpdateBuffer", expected: 24, got: 20 })
    ));
    let mut ub_trailing = vec![0u8; 16 + 9];
    ub_trailing[12..16].copy_from_slice(&8u32.to_le_bytes());
    assert!(matches!(
        UpdateBufferCmd::from_bytes(&ub_trailing),
        Err(FrameBodyError::WrongLength { op: "UpdateBuffer", expected: 24, got: 25 })
    ));

    // FrameBuilder push_* upfront rejections.
    let mut fb = FrameBuilder::new(1 << 20);
    let range = ImageSubresourceRangeWire {
        aspect_mask: 1,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    assert!(matches!(
        fb.push_clear_color_image(&ClearColorImageCmd {
            image_id: 1,
            clear_words: [0; 4],
            ranges: vec![],
        }),
        Err(FrameDecodeError::InvalidLength { length: 0, .. })
    ));
    assert!(matches!(
        fb.push_clear_color_image(&ClearColorImageCmd {
            image_id: 1,
            clear_words: [0; 4],
            ranges: vec![range; MAX_CLEAR_RANGES + 1],
        }),
        Err(FrameDecodeError::InvalidLength { length: 33, .. })
    ));
    assert!(matches!(
        fb.push_clear_depth_stencil_image(&ClearDepthStencilImageCmd {
            image_id: 1,
            depth: f32::NAN,
            stencil: 0,
            aspect_mask: 2,
            ranges: vec![range],
        }),
        Err(FrameDecodeError::InvalidBody(_))
    ));
    assert!(matches!(
        fb.push_clear_depth_stencil_image(&ClearDepthStencilImageCmd {
            image_id: 1,
            depth: 1.0,
            stencil: 0,
            aspect_mask: 2,
            ranges: vec![],
        }),
        Err(FrameDecodeError::InvalidLength { length: 0, .. })
    ));
    assert!(matches!(
        fb.push_update_buffer(&UpdateBufferCmd {
            buffer_id: 1,
            offset: 2,
            data: vec![1, 2, 3, 4],
        }),
        Err(FrameDecodeError::InvalidBody(_))
    ));
    assert!(matches!(
        fb.push_update_buffer(&UpdateBufferCmd {
            buffer_id: 1,
            offset: 0,
            data: vec![],
        }),
        Err(FrameDecodeError::InvalidLength { length: 0, .. })
    ));
    assert!(matches!(
        fb.push_update_buffer(&UpdateBufferCmd {
            buffer_id: 1,
            offset: 0,
            data: vec![1, 2, 3],
        }),
        Err(FrameDecodeError::InvalidBody(_))
    ));
    assert!(matches!(
        fb.push_update_buffer(&UpdateBufferCmd {
            buffer_id: 1,
            offset: 0,
            data: vec![0; MAX_UPDATE_BUFFER_BYTES + 4],
        }),
        Err(FrameDecodeError::InvalidLength { length: 65_540, .. })
    ));
}

#[test]
fn wave9a_capability_bits_and_image_formats_roundtrip() {
    use std::collections::HashSet;

    assert_eq!(HandshakeResponse::CAPS_BC_FORMATS, 1 << 24);
    assert_eq!(HandshakeResponse::CAPS_MULTIVIEW_SUBPASS, 1 << 25);

    let hs = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Amd, 0x1201),
        caps: HandshakeResponse::CAPS_BC_FORMATS
            | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 32,
        profile: None,
    };
    let hs_back: HandshakeResponse = roundtrip(&hs);
    assert_eq!(hs_back.caps, hs.caps);

    let bc_formats = [
        WireImageFormat::Bc1RgbUnorm,
        WireImageFormat::Bc1RgbSrgb,
        WireImageFormat::Bc1RgbaUnorm,
        WireImageFormat::Bc1RgbaSrgb,
        WireImageFormat::Bc2Unorm,
        WireImageFormat::Bc2Srgb,
        WireImageFormat::Bc3Unorm,
        WireImageFormat::Bc3Srgb,
        WireImageFormat::Bc4Unorm,
        WireImageFormat::Bc4Snorm,
        WireImageFormat::Bc5Unorm,
        WireImageFormat::Bc5Snorm,
        WireImageFormat::Bc6hUfloat,
        WireImageFormat::Bc6hSfloat,
        WireImageFormat::Bc7Unorm,
        WireImageFormat::Bc7Srgb,
    ];
    let wave9a_uncompressed = [
        (WireImageFormat::R5G6B5Unorm, 2u32),
        (WireImageFormat::R8Snorm, 1),
        (WireImageFormat::R8Uint, 1),
        (WireImageFormat::R8Sint, 1),
        (WireImageFormat::Rg8Snorm, 2),
        (WireImageFormat::Rg8Uint, 2),
        (WireImageFormat::Rg8Sint, 2),
        (WireImageFormat::Rgba8Snorm, 4),
        (WireImageFormat::Rgba8Uint, 4),
        (WireImageFormat::Rgba8Sint, 4),
        (WireImageFormat::R16Unorm, 2),
        (WireImageFormat::R16Snorm, 2),
        (WireImageFormat::R16Uint, 2),
        (WireImageFormat::R16Sint, 2),
        (WireImageFormat::R16Sfloat, 2),
        (WireImageFormat::Rg16Unorm, 4),
        (WireImageFormat::Rg16Snorm, 4),
        (WireImageFormat::Rg16Uint, 4),
        (WireImageFormat::Rg16Sint, 4),
        (WireImageFormat::Rg16Sfloat, 4),
        (WireImageFormat::Rgba16Unorm, 8),
        (WireImageFormat::Rgba16Snorm, 8),
        (WireImageFormat::Rgba16Uint, 8),
        (WireImageFormat::Rgba16Sint, 8),
        (WireImageFormat::R32Sint, 4),
        (WireImageFormat::Rg32Uint, 8),
        (WireImageFormat::Rg32Sint, 8),
        (WireImageFormat::Rg32Sfloat, 8),
        (WireImageFormat::Rgba32Uint, 16),
        (WireImageFormat::Rgba32Sint, 16),
        (WireImageFormat::B10G11R11Ufloat, 4),
    ];

    assert_eq!(bc_formats.len(), 16);
    assert_eq!(wave9a_uncompressed.len(), 31);
    assert_eq!(WireImageFormat::all().len(), 62);

    let mut seen_discriminants = HashSet::new();
    for &fmt in WireImageFormat::all() {
        let raw = fmt.to_u32();
        assert!(seen_discriminants.insert(raw), "duplicate WireImageFormat discriminant {raw}");
        assert_eq!(WireImageFormat::from_u32(raw), Some(fmt));
        assert_eq!(WireImageFormat::try_from(raw), Ok(fmt));
        assert_eq!(u32::from(fmt), raw);
        let back: WireImageFormat = roundtrip(&fmt);
        assert_eq!(back, fmt);
        assert!(fmt.bytes_per_pixel() >= 1);
    }

    assert_eq!(WireImageFormat::from_u32(0), None);
    assert_eq!(WireImageFormat::from_u32(u32::MAX), None);

    for fmt in bc_formats {
        assert!(fmt.is_bc());
        assert_eq!(fmt.block_extent(), (4, 4));
        assert_eq!(fmt.bytes_per_pixel(), 1);
        let expected_block_bytes = match fmt {
            WireImageFormat::Bc1RgbUnorm
            | WireImageFormat::Bc1RgbSrgb
            | WireImageFormat::Bc1RgbaUnorm
            | WireImageFormat::Bc1RgbaSrgb
            | WireImageFormat::Bc4Unorm
            | WireImageFormat::Bc4Snorm => 8,
            _ => 16,
        };
        assert_eq!(fmt.block_bytes(), expected_block_bytes);
    }

    for (fmt, expected_bpp) in wave9a_uncompressed {
        assert!(!fmt.is_bc());
        assert_eq!(fmt.block_extent(), (1, 1));
        assert_eq!(fmt.bytes_per_pixel(), expected_bpp);
        assert_eq!(fmt.block_bytes(), expected_bpp);
    }

    let bc_img = ImageCreatePayload {
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 0x9A01),
        backing_region: ResourceId::new(IdNamespace::IcdRuntime, 0x9A02),
        region_offset: 0,
        format: WireImageFormat::Bc7Srgb.to_u32(),
        width: 256,
        height: 256,
        depth: 1,
        mip_levels: 9,
        array_layers: 1,
        usage: 0x04,
        samples: 1,
    };
    assert!(bc_img.validate().is_ok());
    assert_eq!(roundtrip(&bc_img), bc_img);
}

#[test]
fn wave9a_image_create_validate_bc_and_overflow() {
    let base = ImageCreatePayload {
        image_id: ResourceId::new(IdNamespace::IcdRuntime, 1),
        backing_region: ResourceId::new(IdNamespace::IcdRuntime, 2),
        region_offset: 0,
        format: WireImageFormat::Bc1RgbaUnorm.to_u32(),
        width: 16,
        height: 16,
        depth: 1,
        mip_levels: 5, // 16, 8, 4, 2, 1
        array_layers: 2,
        usage: 0x04,
        samples: 1,
    };
    assert!(base.validate().is_ok());

    // Non-multiple-of-4 BC dimensions (partial block) are valid.
    let mut partial_bc = base.clone();
    partial_bc.width = 6;
    partial_bc.height = 6;
    partial_bc.mip_levels = 3;
    assert!(partial_bc.validate().is_ok());

    // Valid uncompressed 4x MSAA and packed formats.
    for fmt in [
        WireImageFormat::R5G6B5Unorm,
        WireImageFormat::B10G11R11Ufloat,
        WireImageFormat::Rg32Sfloat,
        WireImageFormat::Rgba16Unorm,
    ] {
        let img = ImageCreatePayload {
            format: fmt.to_u32(),
            mip_levels: 1,
            samples: 4,
            ..base.clone()
        };
        assert!(img.validate().is_ok(), "expected {fmt:?} to validate");
    }

    // Unknown format.
    let mut bad_fmt = base.clone();
    bad_fmt.format = 999_999;
    assert!(bad_fmt.validate().is_err());

    // Zero extents / mip_levels / array_layers.
    for mut bad in [base.clone(), base.clone(), base.clone(), base.clone(), base.clone()] {
        bad.width = 0;
        assert!(bad.validate().is_err());
    }
    let mut bad_h = base.clone();
    bad_h.height = 0;
    assert!(bad_h.validate().is_err());
    let mut bad_d = base.clone();
    bad_d.depth = 0;
    assert!(bad_d.validate().is_err());
    let mut bad_m = base.clone();
    bad_m.mip_levels = 0;
    assert!(bad_m.validate().is_err());
    let mut bad_l = base.clone();
    bad_l.array_layers = 0;
    assert!(bad_l.validate().is_err());

    // Excessive mip levels.
    let mut too_many_mips = base.clone();
    too_many_mips.mip_levels = 6; // max for 16x16 is 5
    assert!(too_many_mips.validate().is_err());

    let mut shift_overflow_mips = base.clone();
    shift_overflow_mips.mip_levels = 33;
    assert!(shift_overflow_mips.validate().is_err());

    // BC + 4x MSAA rejected; BC + depth > 1 rejected; invalid samples rejected.
    let mut bc_msaa = base.clone();
    bc_msaa.mip_levels = 1;
    bc_msaa.array_layers = 1;
    bc_msaa.samples = 4;
    assert!(bc_msaa.validate().is_err());

    let mut bc_3d = base.clone();
    bc_3d.depth = 2;
    assert!(bc_3d.validate().is_err());

    // BC + STORAGE (0x08), COLOR_ATTACHMENT (0x10), DEPTH_STENCIL_ATTACHMENT (0x20) rejected.
    for bad_usage in [0x08u32, 0x10, 0x20, 0x04 | 0x08, 0x04 | 0x10, 0x04 | 0x20] {
        let mut bc_bad_usage = base.clone();
        bc_bad_usage.usage = bad_usage;
        assert!(
            bc_bad_usage.validate().is_err(),
            "expected BC usage {bad_usage:#x} to be rejected"
        );
    }

    let mut bad_samples = base.clone();
    bad_samples.format = WireImageFormat::Rgba8Unorm.to_u32();
    bad_samples.samples = 2;
    assert!(bad_samples.validate().is_err());

    // Footprint and region_offset overflow checks.
    let overflow_dim = ImageCreatePayload {
        format: WireImageFormat::Rgba32Uint.to_u32(),
        width: u32::MAX,
        height: u32::MAX,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        ..base.clone()
    };
    assert!(overflow_dim.validate().is_err());

    let overflow_bc = ImageCreatePayload {
        format: WireImageFormat::Bc7Unorm.to_u32(),
        width: u32::MAX,
        height: u32::MAX,
        depth: 1,
        mip_levels: 1,
        array_layers: 16,
        ..base.clone()
    };
    assert!(overflow_bc.validate().is_err());

    let mut overflow_offset = base.clone();
    overflow_offset.region_offset = u64::MAX - 4;
    assert!(overflow_offset.validate().is_err());
}

#[test]
fn wave9a_frame_ops_roundtrip_and_wire_layouts() {
    use aqueduct_gpu::{
        FrameBuilder, FrameDecoder, FrameOp, ResetEventCmd, SetEventCmd, SetViewIndexCmd,
        WaitEventsCmd, MAX_WAIT_EVENTS,
    };

    for (raw, expected) in [
        (0x0089u16, FrameOp::SetViewIndex),
        (0x0078u16, FrameOp::SetEvent),
        (0x0079u16, FrameOp::ResetEvent),
        (0x007Au16, FrameOp::WaitEvents),
    ] {
        assert_eq!(expected.as_u16(), raw);
        assert_eq!(u16::from(expected), raw);
        assert_eq!(FrameOp::from_u16(raw), Some(expected));
        assert_eq!(FrameOp::try_from(raw), Ok(expected));
        assert!(expected.valid_for_frame());
        assert!(FrameOp::all().contains(&expected));
    }

    assert!(FrameOp::SetViewIndex.is_valid_in_render_pass());
    assert!(!FrameOp::SetEvent.is_valid_in_render_pass());
    assert!(!FrameOp::ResetEvent.is_valid_in_render_pass());
    assert!(FrameOp::WaitEvents.is_valid_in_render_pass());
    assert!(FrameOp::PipelineBarrier.is_valid_in_render_pass());

    assert_eq!(MAX_WAIT_EVENTS, 64);
    assert_eq!(SetViewIndexCmd::SIZE, 4);
    assert_eq!(SetEventCmd::SIZE, 12);
    assert_eq!(ResetEventCmd::SIZE, 12);
    assert_eq!(WaitEventsCmd::HEADER_SIZE, 20);

    let set_view = SetViewIndexCmd { view_index: 3 };
    let set_ev = SetEventCmd {
        event_id: 42,
        stage_mask: 0x0000_0001_0000_0800,
    };
    let reset_ev = ResetEventCmd {
        event_id: 42,
        stage_mask: 0x0000_0000_0000_0400,
    };
    let wait_ev = WaitEventsCmd {
        src_stage_mask: 0x0000_0000_0000_0800,
        dst_stage_mask: 0x0000_0000_0000_2000,
        event_ids: vec![42, 43, 44],
    };
    let wait_ev_max = WaitEventsCmd {
        src_stage_mask: 1,
        dst_stage_mask: 2,
        event_ids: (1..=(MAX_WAIT_EVENTS as u32)).collect(),
    };

    assert_eq!(wait_ev.to_bytes().len(), 20 + 3 * 4);
    assert_eq!(wait_ev_max.to_bytes().len(), 20 + MAX_WAIT_EVENTS * 4);

    let mut fb = FrameBuilder::new(64 * 1024);
    fb.push_set_event(set_ev).unwrap();
    fb.push_wait_events(&wait_ev).unwrap();
    fb.push_wait_events(&wait_ev_max).unwrap();
    fb.push_set_view_index(set_view.view_index).unwrap();
    fb.push_reset_event(reset_ev).unwrap();

    let buf = fb.into_buf();
    let mut dec = FrameDecoder::new(&buf);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::SetEvent);
    assert_eq!(SetEventCmd::from_bytes(body).unwrap(), set_ev);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::WaitEvents);
    assert_eq!(WaitEventsCmd::from_bytes(body).unwrap(), wait_ev);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::WaitEvents);
    assert_eq!(WaitEventsCmd::from_bytes(body).unwrap(), wait_ev_max);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::SetViewIndex);
    assert_eq!(SetViewIndexCmd::from_bytes(body).unwrap(), set_view);

    let (op, body) = dec.next().unwrap().unwrap();
    assert_eq!(op, FrameOp::ResetEvent);
    assert_eq!(ResetEventCmd::from_bytes(body).unwrap(), reset_ev);

    assert!(dec.next().unwrap().is_none());
}

#[test]
fn wave9a_hostile_truncated_oversized_and_overflow_wire_decode() {
    use aqueduct_gpu::{
        FrameBodyError, FrameBuilder, FrameDecodeError, ResetEventCmd, SetEventCmd,
        SetViewIndexCmd, WaitEventsCmd, MAX_WAIT_EVENTS,
    };

    // Fixed-size Wave 9A structs reject truncated and trailing bytes.
    assert!(matches!(
        SetViewIndexCmd::from_bytes(&[0u8; 3]),
        Err(FrameBodyError::WrongLength { op: "SetViewIndex", expected: 4, got: 3 })
    ));
    assert!(matches!(
        SetViewIndexCmd::from_bytes(&[0u8; 5]),
        Err(FrameBodyError::WrongLength { op: "SetViewIndex", expected: 4, got: 5 })
    ));
    assert!(matches!(
        SetEventCmd::from_bytes(&[0u8; 11]),
        Err(FrameBodyError::WrongLength { op: "SetEvent", expected: 12, got: 11 })
    ));
    assert!(matches!(
        SetEventCmd::from_bytes(&[0u8; 13]),
        Err(FrameBodyError::WrongLength { op: "SetEvent", expected: 12, got: 13 })
    ));
    assert!(matches!(
        ResetEventCmd::from_bytes(&[0u8; 11]),
        Err(FrameBodyError::WrongLength { op: "ResetEvent", expected: 12, got: 11 })
    ));
    assert!(matches!(
        ResetEventCmd::from_bytes(&[0u8; 13]),
        Err(FrameBodyError::WrongLength { op: "ResetEvent", expected: 12, got: 13 })
    ));

    // WaitEvents hostile cases: short header, count == 0, count > 64, u32::MAX, truncated, trailing.
    assert!(matches!(
        WaitEventsCmd::from_bytes(&[0u8; 19]),
        Err(FrameBodyError::WrongLength { op: "WaitEvents", expected: 20, got: 19 })
    ));
    let mut we_hdr = [0u8; 20];
    assert!(matches!(
        WaitEventsCmd::from_bytes(&we_hdr),
        Err(FrameBodyError::CountZero { op: "WaitEvents" })
    ));
    we_hdr[0..4].copy_from_slice(&((MAX_WAIT_EVENTS as u32) + 1).to_le_bytes());
    assert!(matches!(
        WaitEventsCmd::from_bytes(&we_hdr),
        Err(FrameBodyError::CountTooLarge { op: "WaitEvents", count: 65, max: 64 })
    ));
    we_hdr[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        WaitEventsCmd::from_bytes(&we_hdr),
        Err(FrameBodyError::CountTooLarge { op: "WaitEvents", max: 64, .. })
    ));

    let mut we_truncated = vec![0u8; 20 + 4];
    we_truncated[0..4].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        WaitEventsCmd::from_bytes(&we_truncated),
        Err(FrameBodyError::WrongLength { op: "WaitEvents", expected: 28, got: 24 })
    ));

    let mut we_trailing = vec![0u8; 20 + 5];
    we_trailing[0..4].copy_from_slice(&1u32.to_le_bytes());
    assert!(matches!(
        WaitEventsCmd::from_bytes(&we_trailing),
        Err(FrameBodyError::WrongLength { op: "WaitEvents", expected: 24, got: 25 })
    ));

    // FrameBuilder push_wait_events upfront rejections.
    let mut fb = FrameBuilder::new(1 << 20);
    assert!(matches!(
        fb.push_wait_events(&WaitEventsCmd {
            src_stage_mask: 1,
            dst_stage_mask: 2,
            event_ids: vec![],
        }),
        Err(FrameDecodeError::InvalidLength { length: 0, .. })
    ));
    assert!(matches!(
        fb.push_wait_events(&WaitEventsCmd {
            src_stage_mask: 1,
            dst_stage_mask: 2,
            event_ids: vec![1; MAX_WAIT_EVENTS + 1],
        }),
        Err(FrameDecodeError::InvalidLength { length: 65, .. })
    ));
}

#[test]
fn handshake_response_profile_roundtrip_and_sanitize() {
    use aqueduct_gpu::{
        BackendProfile, DEPTH_FMT_D16_UNORM, DEPTH_FMT_D24_UNORM_S8_UINT, DEPTH_FMT_D32_SFLOAT,
    };
    let intel = BackendProfile {
        subgroup_size: 16,
        max_vgprs: 128,
        depth_formats: DEPTH_FMT_D16_UNORM | DEPTH_FMT_D32_SFLOAT | DEPTH_FMT_D24_UNORM_S8_UINT,
        va_bits: 48,
        arch_name: "Intel Xe2".into(),
        ir_summary: "; Intel Xe2 GIR executable".into(),
    };
    let hs = HandshakeResponse {
        protocol_version: 1,
        backend: BackendId::new(GpuVendor::Intel, 20),
        caps: HandshakeResponse::CAPS_FULL_GRAPHICS,
        max_frame_bytes: 1 << 20,
        max_fences_inflight: 16,
        profile: Some(intel.clone()),
    };
    let back: HandshakeResponse = roundtrip(&hs);
    assert_eq!(back.resolved_profile(), intel);
}
