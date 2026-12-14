//! End-to-end wire test: client talks to a stub host over a
//! `UnixStream` pair. Exercises handshake, resource creation, frame
//! submit + fence wait, and event reception — without a real GPU.
//!
//! The stub host is the minimum protocol-correct responder: it
//! reads request envelopes, replies with hardcoded responses, and
//! injects async events on cue. Failures here usually mean the
//! envelope flag handling, postcard schema, or class-routing logic
//! is wrong.

use std::os::unix::net::UnixStream;
use std::thread;

use aqueduct::envelope::flag;
use aqueduct::Connection;
use aqueduct_gpu::{backends::{BackendId, GpuVendor}, ids::{IdNamespace, ResourceId},
                    opcodes::*, payloads::*, CLASS_GPU};
use aqueduct_gpu_client::{GpuClient, GpuEvent, MAX_INLINE_BUFFER_CHUNK, PROTOCOL_VERSION};

/// Spin up a paired connection: client + a "host" Connection the
/// test thread can drive directly.
fn paired() -> (GpuClient, Connection) {
    let (a, b) = UnixStream::pair().expect("socketpair");
    let client_conn = Connection::wrap(a).expect("wrap client");
    let host_conn   = Connection::wrap(b).expect("wrap host");
    (GpuClient::new(client_conn), host_conn)
}

/// Encode a payload, send as a response on the host side.
fn host_reply<T: serde::Serialize>(
    host: &mut Connection,
    op: u16,
    payload: &T,
) {
    let bytes = postcard::to_stdvec(payload).expect("encode");
    host.send_message(CLASS_GPU, op, flag::IS_RESPONSE, &bytes)
        .expect("host send reply");
}

fn host_event<T: serde::Serialize>(
    host: &mut Connection,
    op: u16,
    payload: &T,
) {
    let bytes = postcard::to_stdvec(payload).expect("encode");
    host.send_message(CLASS_GPU, op, flag::ASYNC_EVENT, &bytes)
        .expect("host send event");
}

#[test]
fn handshake_negotiates_protocol_version() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let req = host.recv_message().expect("host recv handshake");
        assert_eq!(req.opcode_class, CLASS_GPU);
        assert_eq!(req.op, OP_GPU_HANDSHAKE);
        let p: HandshakePayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(p.protocol_version, PROTOCOL_VERSION);
        assert_eq!(p.client_kind, ClientKind::FrescodRenderer);

        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Apple, 4),
            caps: HandshakeResponse::CAPS_COMPUTE
                | HandshakeResponse::CAPS_SHARE_SURFACE,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 64,
            profile: None,
        });
        host
    });

    let resp = client.handshake(ClientKind::FrescodRenderer).unwrap().clone();
    assert_eq!(resp.protocol_version, PROTOCOL_VERSION);
    assert_eq!(resp.backend.vendor, GpuVendor::Apple);
    assert_eq!(resp.max_frame_bytes, 1 << 20);

    host_thread.join().unwrap();
}

#[test]
fn allocate_memory_returns_host_token() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        // Handshake first.
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0,
            max_frame_bytes: 4096,
            max_fences_inflight: 16,
            profile: None,
        });

        // Memory create.
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_MEMORY_CREATE);
        let p: MemoryCreatePayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(p.size, 64 * 1024);
        assert_eq!(p.usage, MemoryUsage::BufferBacking);
        // ID should be in the IcdRuntime namespace (top 4 bits = 0xF).
        assert_eq!(p.region_id.namespace(), Some(IdNamespace::IcdRuntime));

        host_reply(&mut host, OP_GPU_MEMORY_CREATE, &MemoryCreateResponse {
            region_id: p.region_id,
            size: 64 * 1024,
            host_va_hint: 0xDEAD_BEEF_0000,
            atrium_gpu_token: [0xAB; 32],
        });
        host
    });

    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let resp = client.allocate_memory(64 * 1024, MemoryUsage::BufferBacking).unwrap();
    assert_eq!(resp.size, 64 * 1024);
    assert_eq!(resp.atrium_gpu_token, [0xAB; 32]);

    host_thread.join().unwrap();
}

#[test]
fn fire_and_forget_image_create_does_not_block() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0, max_frame_bytes: 4096, max_fences_inflight: 16, profile: None,
        });

        // We should receive an image-create with NO response expected.
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_IMAGE_CREATE);
        assert_eq!(req.flags & flag::RESPONSE_EXPECTED, 0,
            "fire-and-forget ops must not set RESPONSE_EXPECTED");
        let p: ImageCreatePayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(p.samples, 1);
        host
    });

    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0), // overwritten by alloc_id
        backing_region: ResourceId::new(IdNamespace::IcdRuntime, 0x1),
        region_offset: 0,
        format: 37, width: 1280, height: 720, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    assert_eq!(id.namespace(), Some(IdNamespace::IcdRuntime));

    host_thread.join().unwrap();
}

#[test]
fn submit_frame_then_wait_fence() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0, max_frame_bytes: 1 << 16, max_fences_inflight: 16, profile: None,
        });

        // Fence create (fire-and-forget).
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_FENCE_CREATE);

        // Submit frame (fire-and-forget).
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_SUBMIT_FRAME);
        let p: SubmitFramePayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(p.timeline, 42);
        assert!(!p.command_buf.is_empty());

        // Wait fence (request-response).
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_WAIT_FENCE);
        let p: WaitFencePayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_WAIT_FENCE, &WaitFenceResponse {
            fence_id: p.fence_id,
            signalled: true,
        });
        host
    });

    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &[0; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    client.submit_frame(fence, fb, 42).unwrap();
    let signalled = client.wait_fence(fence, 1_000_000_000).unwrap();
    assert!(signalled);

    host_thread.join().unwrap();
}

#[test]
fn shader_resolve_miss_propagates_as_error() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0, max_frame_bytes: 4096, max_fences_inflight: 16, profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_SHADER_RESOLVE);
        let p: ShaderResolvePayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_SHADER_RESOLVE, &ShaderResolveResponse {
            bytecode_hash: p.bytecode_hash,
            status: ShaderResolveStatus::Miss,
            shader_id: None,
        });
        host
    });

    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let hash = [0xCC; 32];
    let backend = BackendId::new(GpuVendor::AtriumGpu, 1);
    let err = client.resolve_shader(hash, ShaderKind::SpirV, backend).unwrap_err();
    match err {
        aqueduct_gpu_client::GpuClientError::ShaderResolveMissed { hash: h } => {
            assert_eq!(h, hash);
        }
        other => panic!("expected ShaderResolveMissed, got {other:?}"),
    }

    host_thread.join().unwrap();
}

#[test]
fn async_event_arrives_during_request_then_via_recv_event() {
    let (mut client, mut host) = paired();

    let fence_id = ResourceId::new(IdNamespace::IcdRuntime, 0x300);
    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0, max_frame_bytes: 4096, max_fences_inflight: 16, profile: None,
        });

        // Receive memory-create request. BEFORE replying, fire an
        // async fence-signaled event — the client should queue it
        // and not confuse it with the reply.
        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_MEMORY_CREATE);
        let p: MemoryCreatePayload = postcard::from_bytes(&req.payload).unwrap();

        host_event(&mut host, OP_GPU_FENCE_SIGNALED, &FenceSignaledEvent {
            fence_id,
            timeline: 99,
        });

        host_reply(&mut host, OP_GPU_MEMORY_CREATE, &MemoryCreateResponse {
            region_id: p.region_id,
            size: 4096,
            host_va_hint: 0,
            atrium_gpu_token: [0; 32],
        });
        host
    });

    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let _resp = client.allocate_memory(4096, MemoryUsage::Staging).unwrap();

    // The fence-signaled event the host fired before the reply
    // should be in our pending queue.
    let ev = client.recv_event(Some(std::time::Duration::from_secs(1))).unwrap();
    match ev {
        Some(GpuEvent::FenceSignaled(fs)) => {
            assert_eq!(fs.fence_id, fence_id);
            assert_eq!(fs.timeline, 99);
        }
        other => panic!("expected queued FenceSignaled, got {other:?}"),
    }

    host_thread.join().unwrap();
}

#[test]
fn protocol_mismatch_surfaces_error() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        // Reply with a different protocol version.
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: 999,
            backend: BackendId::new(GpuVendor::Software, 0),
            caps: 0, max_frame_bytes: 0, max_fences_inflight: 0, profile: None,
        });
        host
    });

    let err = client.handshake(ClientKind::FrescodRenderer).unwrap_err();
    match err {
        aqueduct_gpu_client::GpuClientError::ProtocolMismatch { client: c, host: h } => {
            assert_eq!(c, PROTOCOL_VERSION);
            assert_eq!(h, 999);
        }
        other => panic!("expected ProtocolMismatch, got {other:?}"),
    }

    host_thread.join().unwrap();
}

#[test]
fn bda_as_and_rt_pipeline_roundtrip() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_FULL_GRAPHICS
                | HandshakeResponse::CAPS_BUFFER_DEVICE_ADDRESS
                | HandshakeResponse::CAPS_RAY_QUERY
                | HandshakeResponse::CAPS_RAY_TRACING_PIPELINE,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_BUFFER_DEVICE_ADDRESS);
        let p: BufferDeviceAddressPayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_BUFFER_DEVICE_ADDRESS, &BufferDeviceAddressResponse {
            address: 0x1000_0000_0000 + u64::from(p.buffer_id.local_id()),
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_AS_BUILD_SIZES);
        let _: AsBuildSizesPayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_AS_BUILD_SIZES, &AsBuildSizesResponse {
            acceleration_structure_size: 4096,
            update_scratch_size: 1024,
            build_scratch_size: 2048,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_AS_CREATE);
        let p: AsCreatePayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_AS_CREATE, &AsCreateResponse {
            as_id: p.as_id,
            device_address: 0x2000_0000_0000,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_RT_PIPELINE_CREATE);
        let p: RtPipelineCreatePayload = postcard::from_bytes(&req.payload).unwrap();
        host_reply(&mut host, OP_GPU_RT_PIPELINE_CREATE, &RtPipelineCreateResponse {
            pipeline_id: p.pipeline_id,
            ok: true,
            diagnostic: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_RT_SHADER_GROUP_HANDLES);
        let p: RtShaderGroupHandlesPayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(p.group_count, 2);
        host_reply(&mut host, OP_GPU_RT_SHADER_GROUP_HANDLES, &RtShaderGroupHandlesResponse {
            handles: vec![0x5A; 64],
            handle_size: 32,
            diagnostic: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_AS_DESTROY);
        let _: AsDestroyPayload = postcard::from_bytes(&req.payload).unwrap();
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.full_graphics());
    assert!(client.buffer_device_address());
    assert!(client.ray_query());
    assert!(client.ray_tracing_pipeline());

    let buf_id = ResourceId::new(IdNamespace::IcdRuntime, 7);
    assert_eq!(client.get_buffer_device_address(buf_id).unwrap(), 0x1000_0000_0007);

    let sizes = client.get_as_build_sizes(AsBuildSizesPayload {
        kind: AccelerationStructureKind::BottomLevel,
        build_flags: 0,
        build_type: 1,
        geometries: vec![],
    }).unwrap();
    assert_eq!(sizes.acceleration_structure_size, 4096);

    let as_resp = client.create_acceleration_structure(AsCreatePayload {
        as_id: ResourceId(0),
        buffer_id: buf_id,
        offset: 0,
        size: 4096,
        kind: AccelerationStructureKind::BottomLevel,
        create_flags: 0,
    }).unwrap();
    assert_eq!(as_resp.device_address, 0x2000_0000_0000);

    let rt_id = client.create_rt_pipeline(RtPipelineCreatePayload {
        pipeline_id: ResourceId(0),
        flags: 0,
        stages: vec![],
        groups: vec![],
        max_ray_recursion_depth: 1,
        state_blob: vec![],
        robust_buffer_access: false,
    }).unwrap();
    let handles = client.get_rt_shader_group_handles(rt_id, 0, 2).unwrap();
    assert_eq!(handles.handle_size, 32);
    assert_eq!(handles.handles.len(), 64);

    client.destroy_acceleration_structure(as_resp.as_id).unwrap();
    host_thread.join().unwrap();
}

#[test]
fn regression_rt_shader_group_handles_rejects_mismatched_length() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_RAY_TRACING_PIPELINE,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_RT_SHADER_GROUP_HANDLES);
        host_reply(&mut host, OP_GPU_RT_SHADER_GROUP_HANDLES, &RtShaderGroupHandlesResponse {
            handles: vec![0x5A; 16], // mismatch: expected 2 * 32 = 64
            handle_size: 32,
            diagnostic: None,
        });
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    let rt_id = ResourceId::new(IdNamespace::IcdRuntime, 42);
    let err = client.get_rt_shader_group_handles(rt_id, 0, 2).unwrap_err();
    match err {
        aqueduct_gpu_client::GpuClientError::Validation { opcode, .. } => {
            assert_eq!(opcode, OP_GPU_RT_SHADER_GROUP_HANDLES);
        }
        other => panic!("expected Validation error, got {other:?}"),
    }
    host_thread.join().unwrap();
}

#[test]
fn query_pool_lifecycle_and_results_roundtrip() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_CHECKED_COMPUTE
                | HandshakeResponse::CAPS_FULL_GRAPHICS
                | HandshakeResponse::CAPS_DESCRIPTOR_INDEXING
                | HandshakeResponse::CAPS_GPU_QUERIES
                | HandshakeResponse::CAPS_DRAW_INDIRECT_COUNT,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_QUERY_POOL_CREATE);
        assert_ne!(req.flags & flag::RESPONSE_EXPECTED, 0);
        let create: QueryPoolCreatePayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(create.query_type, QueryType::Occlusion);
        assert_eq!(create.query_count, 4);
        host_reply(&mut host, OP_GPU_QUERY_POOL_CREATE, &Ok::<(), String>(()));

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_QUERY_POOL_RESET);
        assert_ne!(req.flags & flag::RESPONSE_EXPECTED, 0);
        let reset: QueryPoolResetPayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(reset.pool_id, create.pool_id);
        assert_eq!(reset.first_query, 1);
        assert_eq!(reset.query_count, 2);
        host_reply(&mut host, OP_GPU_QUERY_POOL_RESET, &Ok::<(), String>(()));

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_QUERY_POOL_RESULTS);
        assert_ne!(req.flags & flag::RESPONSE_EXPECTED, 0);
        let get: QueryPoolResultsPayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(get.pool_id, create.pool_id);
        assert_eq!(get.first_query, 0);
        assert_eq!(get.query_count, 4);
        assert_eq!(get.flags, 0x03);
        host_reply(&mut host, OP_GPU_QUERY_POOL_RESULTS, &QueryPoolResultsResponse {
            ready: true,
            values: vec![10, 0, 0, 42],
            availability: vec![1, 1, 1, 1],
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_QUERY_POOL_DESTROY);
        assert_eq!(req.flags & flag::RESPONSE_EXPECTED, 0);
        let destroy: QueryPoolDestroyPayload = postcard::from_bytes(&req.payload).unwrap();
        assert_eq!(destroy.pool_id, create.pool_id);
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.descriptor_indexing());
    assert!(client.gpu_queries());
    assert!(client.draw_indirect_count());

    let pool_id = client.create_query_pool(QueryType::Occlusion, 4).unwrap();
    client.reset_query_pool(pool_id, 1, 2).unwrap();
    let res = client.get_query_pool_results(pool_id, 0, 4, 0x03).unwrap();
    assert!(res.ready);
    assert_eq!(res.values, vec![10, 0, 0, 42]);
    assert_eq!(res.availability, vec![1, 1, 1, 1]);
    client.destroy_query_pool(pool_id).unwrap();

    host_thread.join().unwrap();
}

#[test]
fn query_pool_rejects_invalid_counts_and_malformed_response() {
    let (mut client, mut host) = paired();

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_GPU_QUERIES,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_QUERY_POOL_RESULTS);
        host_reply(&mut host, OP_GPU_QUERY_POOL_RESULTS, &QueryPoolResultsResponse {
            ready: true,
            values: vec![1], // mismatch: requested query_count = 2
            availability: vec![1],
        });
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();

    let err = client.create_query_pool(QueryType::Timestamp, 0).unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_CREATE, .. }
    ));

    let err = client
        .create_query_pool(QueryType::Timestamp, MAX_QUERY_POOL_COUNT + 1)
        .unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_CREATE, .. }
    ));

    let pool_id = ResourceId::new(IdNamespace::IcdRuntime, 9);
    let err = client.reset_query_pool(pool_id, u32::MAX - 1, 4).unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_RESET, .. }
    ));
    let err = client
        .reset_query_pool(pool_id, 0, MAX_QUERY_POOL_COUNT + 1)
        .unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_RESET, .. }
    ));

    let err = client
        .get_query_pool_results(pool_id, 0, MAX_QUERY_POOL_COUNT + 1, 0)
        .unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_RESULTS, .. }
    ));

    let err = client.get_query_pool_results(pool_id, 0, 2, 0).unwrap_err();
    assert!(matches!(
        err,
        aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_QUERY_POOL_RESULTS, .. }
    ));

    host_thread.join().unwrap();
}

#[test]
fn wave7_caps_and_image_create_samples_roundtrip() {
    let (mut client, mut host) = paired();
    assert!(!client.msaa_4x());
    assert!(!client.timeline_semaphore());
    assert!(!client.shader_i64_f16());

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_MSAA_4X
                | HandshakeResponse::CAPS_TIMELINE_SEMAPHORE
                | HandshakeResponse::CAPS_SHADER_I64_F16,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req1 = host.recv_message().unwrap();
        assert_eq!(req1.op, OP_GPU_IMAGE_CREATE);
        let p1: ImageCreatePayload = postcard::from_bytes(&req1.payload).unwrap();
        assert_eq!(p1.samples, 1);

        let req4 = host.recv_message().unwrap();
        assert_eq!(req4.op, OP_GPU_IMAGE_CREATE);
        let p4: ImageCreatePayload = postcard::from_bytes(&req4.payload).unwrap();
        assert_eq!(p4.samples, 4);
        assert_eq!(p4.width, 800);
        assert_eq!(p4.height, 600);
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.msaa_4x());
    assert!(client.timeline_semaphore());
    assert!(client.shader_i64_f16());

    let backing = ResourceId::new(IdNamespace::IcdRuntime, 0x10);
    let _img1 = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: backing,
        region_offset: 0,
        format: 37,
        width: 800,
        height: 600,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x17,
        samples: 1,
    }).unwrap();

    let _img4 = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: backing,
        region_offset: 0,
        format: 37,
        width: 800,
        height: 600,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x17,
        samples: 4,
    }).unwrap();

    host_thread.join().unwrap();
}

#[test]
fn wave8a_caps_roundtrip() {
    let (mut client, mut host) = paired();
    assert!(!client.shader_i8_i16_dot());
    assert!(!client.extended_cmds());

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_SHADER_I8_I16_DOT
                | HandshakeResponse::CAPS_EXTENDED_CMDS,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.shader_i8_i16_dot());
    assert!(client.extended_cmds());
    assert!(!client.shader_i64_f16());

    host_thread.join().unwrap();
}

#[test]
fn wave9a_caps_formats_and_frame_ops_roundtrip() {
    use aqueduct_gpu::{
        FrameDecoder, FrameOp, ResetEventCmd, SetEventCmd, SetViewIndexCmd, WaitEventsCmd,
    };
    use aqueduct_gpu_client::payloads::WireImageFormat;

    let (mut client, mut host) = paired();
    assert!(!client.bc_formats());
    assert!(!client.multiview_subpass());

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::Amd, 0x1201),
            caps: HandshakeResponse::CAPS_BC_FORMATS
                | HandshakeResponse::CAPS_MULTIVIEW_SUBPASS,
            max_frame_bytes: 1 << 20,
            max_fences_inflight: 16,
            profile: None,
        });

        let req_img = host.recv_message().unwrap();
        assert_eq!(req_img.op, OP_GPU_IMAGE_CREATE);
        let p_img: ImageCreatePayload = postcard::from_bytes(&req_img.payload).unwrap();
        assert_eq!(p_img.format, WireImageFormat::Bc7Srgb.to_u32());
        assert!(p_img.validate().is_ok());

        let req_fence = host.recv_message().unwrap();
        assert_eq!(req_fence.op, OP_GPU_FENCE_CREATE);

        let req_frame = host.recv_message().unwrap();
        assert_eq!(req_frame.op, OP_GPU_SUBMIT_FRAME);
        let frame_payload: SubmitFramePayload = postcard::from_bytes(&req_frame.payload).unwrap();
        assert_eq!(frame_payload.timeline, 42);
        let mut dec = FrameDecoder::new(&frame_payload.command_buf);

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::SetEvent);
        assert_eq!(
            SetEventCmd::from_bytes(body).unwrap(),
            SetEventCmd { event_id: 11, stage_mask: 0x80 }
        );

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::WaitEvents);
        assert_eq!(
            WaitEventsCmd::from_bytes(body).unwrap(),
            WaitEventsCmd { src_stage_mask: 0x80, dst_stage_mask: 0x200, event_ids: vec![11, 12] }
        );

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::SetViewIndex);
        assert_eq!(
            SetViewIndexCmd::from_bytes(body).unwrap(),
            SetViewIndexCmd { view_index: 2 }
        );

        let (op, body) = dec.next().unwrap().unwrap();
        assert_eq!(op, FrameOp::ResetEvent);
        assert_eq!(
            ResetEventCmd::from_bytes(body).unwrap(),
            ResetEventCmd { event_id: 11, stage_mask: 0x40 }
        );

        assert!(dec.next().unwrap().is_none());
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.bc_formats());
    assert!(client.multiview_subpass());
    assert!(!client.extended_cmds());

    let backing = ResourceId::new(IdNamespace::IcdRuntime, 0x20);
    let _img = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: backing,
        region_offset: 0,
        format: WireImageFormat::Bc7Srgb.to_u32(),
        width: 128,
        height: 128,
        depth: 1,
        mip_levels: 8,
        array_layers: 1,
        usage: 0x04,
        samples: 1,
    }).unwrap();

    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push_set_event(SetEventCmd { event_id: 11, stage_mask: 0x80 }).unwrap();
    fb.push_wait_events(&WaitEventsCmd {
        src_stage_mask: 0x80,
        dst_stage_mask: 0x200,
        event_ids: vec![11, 12],
    }).unwrap();
    fb.push_set_view_index(2).unwrap();
    fb.push_reset_event(ResetEventCmd { event_id: 11, stage_mask: 0x40 }).unwrap();
    client.submit_frame(fence, fb, 42).unwrap();

    host_thread.join().unwrap();
}

#[test]
fn write_and_read_buffer_chunk_across_inline_wire_limit() {
    let (mut client, mut host) = paired();
    let total_len = MAX_INLINE_BUFFER_CHUNK + 4096;
    let buf_id = ResourceId::new(IdNamespace::IcdRuntime, 0x99);
    let base_off = 512u64;

    let mut payload = vec![0u8; total_len];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37)) ^ (i >> 8)) as u8;
    }

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0,
            max_frame_bytes: 1 << 16,
            max_fences_inflight: 16,
            profile: None,
        });

        let mut store = vec![0u8; base_off as usize + total_len];
        let mut write_chunks = Vec::new();
        for _ in 0..2 {
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_BUFFER_WRITE);
            let p: BufferWritePayload = postcard::from_bytes(&req.payload).unwrap();
            assert_eq!(p.buffer_id, buf_id);
            let start = p.offset as usize;
            let end = start + p.bytes.len();
            store[start..end].copy_from_slice(&p.bytes);
            write_chunks.push((p.offset, p.bytes.len()));
        }
        assert_eq!(
            write_chunks,
            vec![
                (base_off, MAX_INLINE_BUFFER_CHUNK),
                (base_off + MAX_INLINE_BUFFER_CHUNK as u64, 4096),
            ]
        );

        let mut read_chunks = Vec::new();
        for _ in 0..2 {
            let req = host.recv_message().unwrap();
            assert_eq!(req.op, OP_GPU_BUFFER_READ);
            let p: BufferReadPayload = postcard::from_bytes(&req.payload).unwrap();
            assert_eq!(p.buffer_id, buf_id);
            let start = p.offset as usize;
            let end = start + p.size as usize;
            read_chunks.push((p.offset, p.size as usize));
            host_reply(&mut host, OP_GPU_BUFFER_READ, &BufferReadResponse {
                bytes: store[start..end].to_vec(),
                diagnostic: None,
            });
        }
        assert_eq!(
            read_chunks,
            vec![
                (base_off, MAX_INLINE_BUFFER_CHUNK),
                (base_off + MAX_INLINE_BUFFER_CHUNK as u64, 4096),
            ]
        );
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    client.write_buffer(buf_id, base_off, payload.clone()).unwrap();
    let got = client.read_buffer(buf_id, base_off, total_len as u64).unwrap();
    assert_eq!(got, payload);

    host_thread.join().unwrap();
}

#[test]
fn single_chunk_read_buffer_rejects_mismatched_response_length_and_overflow() {
    let (mut client, mut host) = paired();
    let buf_id = ResourceId::new(IdNamespace::IcdRuntime, 0xAA);

    let host_thread = thread::spawn(move || {
        let _ = host.recv_message().unwrap();
        host_reply(&mut host, OP_GPU_HANDSHAKE, &HandshakeResponse {
            protocol_version: PROTOCOL_VERSION,
            backend: BackendId::new(GpuVendor::AtriumGpu, 1),
            caps: 0,
            max_frame_bytes: 1 << 16,
            max_fences_inflight: 16,
            profile: None,
        });

        let req = host.recv_message().unwrap();
        assert_eq!(req.op, OP_GPU_BUFFER_READ);
        // Reply with 2 bytes instead of requested 8 bytes.
        host_reply(&mut host, OP_GPU_BUFFER_READ, &BufferReadResponse {
            bytes: vec![1, 2],
            diagnostic: None,
        });
        host
    });

    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(matches!(
        client.write_buffer(buf_id, u64::MAX - 2, vec![1, 2, 3, 4]),
        Err(aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_BUFFER_WRITE, .. })
    ));
    assert!(matches!(
        client.read_buffer(buf_id, u64::MAX - 2, 4),
        Err(aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_BUFFER_READ, .. })
    ));
    assert!(matches!(
        client.read_buffer(buf_id, 0, 8),
        Err(aqueduct_gpu_client::GpuClientError::Validation { opcode: OP_GPU_BUFFER_READ, .. })
    ));

    host_thread.join().unwrap();
}
