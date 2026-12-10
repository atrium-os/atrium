//! End-to-end tests: real listener thread + real
//! aqueduct-gpu-client client. Goes over a real Unix socket; no
//! mocks.
//!
//! Note this crate depends on `aqueduct-gpu-client` as a dev-only
//! dependency so the host integration tests can drive it as a real
//! client. (Production usage flows the other direction: clients
//! depend on the protocol crate; the host doesn't depend on the
//! client.)

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aqueduct::Connection;
use aqueduct_gpu::{
    backends::GpuVendor,
    payloads::{ClientKind, MemoryUsage, ShaderKind},
};
use aqueduct_gpu_client::GpuClient;
use aqueduct_gpu_host::{Listener, StubBackend};

/// Create a unique socket path under a tempdir so parallel tests
/// don't collide.
fn tmp_socket(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("aqueduct-gpu-test-{}-{}.sock",
                   std::process::id(), name));
    p
}

#[test]
fn handshake_against_stub_backend() {
    let sock = tmp_socket("handshake");
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend).unwrap();

    let server_thread = thread::spawn(move || {
        // accept_loop blocks; let the first connection drive a
        // handshake then drop everything.
        let _ = listener.accept_loop();
    });

    // Give the listener a moment to actually bind.
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    let resp = client.handshake(ClientKind::FrescodRenderer).unwrap().clone();
    assert_eq!(resp.backend.vendor, GpuVendor::Software);
    assert_eq!(resp.max_frame_bytes, 1 << 20);

    drop(client);
    // server_thread will exit when the listener's socket is removed
    // on Drop or the process ends; for tests we leak the thread.
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn memory_create_against_stub_backend() {
    let sock = tmp_socket("memory");
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let resp = client.allocate_memory(64 * 1024, MemoryUsage::BufferBacking).unwrap();
    assert_eq!(resp.size, 64 * 1024);
    assert_eq!(resp.atrium_gpu_token[31], 0xAB);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn submit_frame_signals_fence() {
    use aqueduct_gpu::opcodes::FrameOp;

    let sock = tmp_socket("frame");
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend.clone()).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &[0; 16]).unwrap();
    fb.push(FrameOp::Draw, &[1, 2, 3, 4]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    client.submit_frame(fence, fb, 1).unwrap();

    // Stub backend signals fences immediately, so we should see
    // either the async event or a positive wait_fence response.
    let signalled = client.wait_fence(fence, 1_000_000_000).unwrap();
    assert!(signalled);

    assert_eq!(backend.submission_count(), 1);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn pre_handshake_op_rejected() {
    let sock = tmp_socket("prehs");
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    // Bypass the GpuClient handshake helper by talking directly.
    let mut conn = Connection::connect(&sock).unwrap();
    use aqueduct::envelope::flag;
    use aqueduct_gpu::{CLASS_GPU, opcodes::OP_GPU_MEMORY_CREATE};
    use aqueduct_gpu::payloads::MemoryCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};

    let req = MemoryCreatePayload {
        region_id: ResourceId::new(IdNamespace::IcdRuntime, 1),
        size: 1024,
        usage: MemoryUsage::Staging,
    };
    let payload = postcard::to_stdvec(&req).unwrap();
    conn.send_message(CLASS_GPU, OP_GPU_MEMORY_CREATE,
                       flag::RESPONSE_EXPECTED, &payload).unwrap();

    // The server should refuse with a validation error event, not
    // process the memory create.
    let m = conn.recv_message().unwrap();
    assert_eq!(m.opcode_class, CLASS_GPU);
    assert_eq!(m.op, aqueduct_gpu::opcodes::OP_GPU_VALIDATION_ERR);

    drop(conn);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn software_backend_renders_rect_end_to_end() {
    // Full client→listener→SoftwareBackend→tiny-skia path:
    // - client connects, handshake
    // - client creates an image (SoftwareBackend allocates Pixmap)
    // - client builds a frame with one rect, submits it
    // - SoftwareBackend dispatches via TinySkiaRenderer
    // - read back the rendered pixels from the backend
    //
    // This is the demonstration artifact for Phase 1.3c — proof
    // that aqueduct-gpu produces real pixels through tier-1 SW.
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, RectOpParams, BUILTIN_PIPELINE_RECT,
    };

    let sock = tmp_socket("sw_render");
    let backend = Arc::new(StubBackend::new()); // placeholder for the path below

    // We want direct access to the backend's read_image_pixels after
    // dispatch — but the listener takes Arc<dyn Backend>. Use a
    // SoftwareBackend instead and keep a separate Arc handle for
    // the test to read back pixels.
    drop(backend);
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();

    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    // Create a backing memory region and an image of 64x64.
    let mem = client.allocate_memory(64 * 64 * 4, MemoryUsage::ImageBacking).unwrap();

    // SoftwareBackend pre-assigns image IDs in the client; we need
    // to know the ID the client picks so we can read pixels back.
    // Construct the image and capture its assigned ID.
    let image_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0), // overwritten by alloc_id
        backing_region: mem.region_id,
        region_offset: 0,
        format: 37, // VK_FORMAT_R8G8B8A8_UNORM
        width: 64,
        height: 64,
        depth: 1,
        mip_levels: 1,
        array_layers: 1,
        usage: 0x07,
        samples: 1,
    }).unwrap();

    // Give the session thread a moment to dispatch image_created
    // into the backend (it's a fire-and-forget op).
    thread::sleep(Duration::from_millis(20));

    // Build a frame that fills the image with cyan via the rect pipeline.
    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: image_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();

    let rect_pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_RECT);
    fb.push(FrameOp::BindPipeline, &rect_pipe.raw().to_le_bytes()).unwrap();

    let params = RectOpParams {
        x: 0.0, y: 0.0, w: 64.0, h: 64.0,
        r: 0.0, g: 1.0, b: 1.0, a: 1.0, // cyan
    };
    let mut pc_body = vec![0u8; 4]; // stage_mask + offset + reserved
    pc_body.extend_from_slice(&params.to_bytes());
    fb.push(FrameOp::PushConstants, &pc_body).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();

    // Give the session another beat to finish dispatch.
    thread::sleep(Duration::from_millis(50));

    let pixels = sw_backend.read_image_pixels(image_id)
        .expect("SoftwareBackend should have pixels for the image");
    assert_eq!(pixels.len(), 64 * 64 * 4);

    // tiny-skia stores RGBA premultiplied. Cyan at full alpha
    // round-trips to (0, 255, 255, 255). Check the centre pixel.
    let centre = ((32 * 64) + 32) * 4;
    assert_eq!(pixels[centre + 0],   0, "R at centre");
    assert_eq!(pixels[centre + 1], 255, "G at centre");
    assert_eq!(pixels[centre + 2], 255, "B at centre");
    assert_eq!(pixels[centre + 3], 255, "A at centre");

    // Backend telemetry should show one submission and zero failures.
    assert_eq!(sw_backend.submission_count(), 1);
    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn software_backend_renders_textured_rect_end_to_end() {
    // Full path for the textured-rect built-in pipeline:
    // - create a 4x4 atlas image, upload red pixels via write_image
    // - create a 64x64 target image
    // - draw the atlas, scaled, into the target via the textured-rect pipeline
    // - read back target pixels and verify they're red
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, TexturedRectOpParams, BUILTIN_PIPELINE_TEXTURED_RECT,
    };

    let sock = tmp_socket("sw_textured");
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();

    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    // Memory for atlas + target.
    let atlas_mem = client.allocate_memory(4 * 4 * 4, MemoryUsage::ImageBacking).unwrap();
    let target_mem = client.allocate_memory(64 * 64 * 4, MemoryUsage::ImageBacking).unwrap();

    // Atlas (4×4 red).
    let atlas_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: atlas_mem.region_id,
        region_offset: 0,
        format: 37, width: 4, height: 4, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();

    // Target.
    let target_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: target_mem.region_id,
        region_offset: 0,
        format: 37, width: 64, height: 64, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();

    // Let session register both images in the backend.
    thread::sleep(Duration::from_millis(30));

    // Upload 4x4 red atlas (RGBA8 premultiplied: (255, 0, 0, 255)).
    let mut atlas_pixels = vec![0u8; 4 * 4 * 4];
    for px in atlas_pixels.chunks_exact_mut(4) {
        px[0] = 255; // R
        px[1] = 0;   // G
        px[2] = 0;   // B
        px[3] = 255; // A
    }
    client.write_image(atlas_id, 4 * 4, atlas_pixels).unwrap();

    // Build a frame: clear black, textured-rect from atlas to target.
    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: target_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();

    let pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_TEXTURED_RECT);
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();

    let params = TexturedRectOpParams {
        dst_x: 0.0, dst_y: 0.0, dst_w: 64.0, dst_h: 64.0,
        atlas_image_id: atlas_id.raw(),
        src_u0: 0.0, src_v0: 0.0, src_u1: 4.0, src_v1: 4.0,
        tint_r: 1.0, tint_g: 1.0, tint_b: 1.0, tint_a: 1.0,
    };
    let mut pc_body = vec![0u8; 4]; // stage_mask+offset+reserved
    pc_body.extend_from_slice(&params.to_bytes());
    fb.push(FrameOp::PushConstants, &pc_body).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();

    thread::sleep(Duration::from_millis(50));

    let pixels = sw_backend.read_image_pixels(target_id)
        .expect("target pixels");
    assert_eq!(pixels.len(), 64 * 64 * 4);
    let centre = ((32 * 64) + 32) * 4;
    assert_eq!(pixels[centre + 0], 255, "R at centre");
    assert_eq!(pixels[centre + 1],   0, "G at centre");
    assert_eq!(pixels[centre + 2],   0, "B at centre");
    assert_eq!(pixels[centre + 3], 255, "A at centre");

    assert_eq!(sw_backend.submission_count(), 1);
    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn write_image_region_patches_subrect_only() {
    // Upload a fully-red 16×16 image, then patch a 4×4 green sub-rect
    // at offset (6, 6). Render the patched image via textured-rect
    // pipeline and verify (a) centre pixel is green (from the patch)
    // and (b) corner pixels are still red.
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, TexturedRectOpParams,
        BUILTIN_PIPELINE_TEXTURED_RECT,
    };

    let sock = tmp_socket("write_region");
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();
    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let atlas_mem  = client.allocate_memory(16*16*4, MemoryUsage::ImageBacking).unwrap();
    let target_mem = client.allocate_memory(64*64*4, MemoryUsage::ImageBacking).unwrap();
    let atlas = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0), backing_region: atlas_mem.region_id, region_offset: 0,
        format: 37, width: 16, height: 16, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    let target = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0), backing_region: target_mem.region_id, region_offset: 0,
        format: 37, width: 64, height: 64, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    thread::sleep(Duration::from_millis(30));

    // Initial: fill atlas red.
    let mut red = vec![0u8; 16*16*4];
    for px in red.chunks_exact_mut(4) { px[0]=255; px[3]=255; }
    client.write_image(atlas, 16*4, red).unwrap();

    // Patch a 4×4 green sub-rect at (6, 6).
    let mut green = vec![0u8; 4*4*4];
    for px in green.chunks_exact_mut(4) { px[1]=255; px[3]=255; }
    client.write_image_region(atlas, 6, 6, 4, 4, 4*4, green).unwrap();

    // Render atlas scaled into target.
    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: target.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();
    let pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_TEXTURED_RECT);
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
    let params = TexturedRectOpParams {
        dst_x: 0.0, dst_y: 0.0, dst_w: 64.0, dst_h: 64.0,
        atlas_image_id: atlas.raw(),
        src_u0: 0.0, src_v0: 0.0, src_u1: 16.0, src_v1: 16.0,
        tint_r: 1.0, tint_g: 1.0, tint_b: 1.0, tint_a: 1.0,
    };
    let mut pc = vec![0u8; 4];
    pc.extend_from_slice(&params.to_bytes());
    fb.push(FrameOp::PushConstants, &pc).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();
    thread::sleep(Duration::from_millis(50));

    let pixels = sw_backend.read_image_pixels(target).expect("pixels");
    // Atlas (8, 8) is inside the green patch (6..10). With src→dst
    // scale 4×, target pixel (32, 32) samples atlas (8, 8) ⇒ green.
    let centre = (32 * 64 + 32) * 4;
    assert_eq!(pixels[centre + 0],   0, "centre R should be from green patch");
    assert_eq!(pixels[centre + 1], 255, "centre G");
    // Atlas (0, 0) is OUTSIDE the patch; target (0, 0) ⇒ red.
    let corner = (0 * 64 + 0) * 4;
    assert_eq!(pixels[corner + 0], 255, "corner R should still be red");
    assert_eq!(pixels[corner + 1],   0, "corner G");

    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn software_backend_handles_multi_renderpass_frame() {
    // Two renderpasses in one frame:
    //   pass 1: render a solid red 8×8 image (acts as a generated atlas)
    //   pass 2: textured-rect from pass 1's image into a 64×64 target
    // Verifies the backend partitions renderpasses correctly, that
    // pass 1's output is observable as a source image in pass 2, and
    // that both target Pixmaps get re-inserted between passes.
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, RectOpParams, TexturedRectOpParams,
        BUILTIN_PIPELINE_RECT, BUILTIN_PIPELINE_TEXTURED_RECT,
    };

    let sock = tmp_socket("sw_multipass");
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();

    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    // Pass-1 target: 8×8 atlas.
    let atlas_mem = client.allocate_memory(8 * 8 * 4, MemoryUsage::ImageBacking).unwrap();
    let atlas_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: atlas_mem.region_id, region_offset: 0,
        format: 37, width: 8, height: 8, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    // Pass-2 target: 64×64 screen.
    let screen_mem = client.allocate_memory(64 * 64 * 4, MemoryUsage::ImageBacking).unwrap();
    let screen_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: screen_mem.region_id, region_offset: 0,
        format: 37, width: 64, height: 64, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    thread::sleep(Duration::from_millis(30));

    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();

    // ── Pass 1: fill atlas with red via the rect pipeline ────────
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: atlas_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();
    let rect_pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_RECT);
    fb.push(FrameOp::BindPipeline, &rect_pipe.raw().to_le_bytes()).unwrap();
    let mut pc = vec![0u8; 4];
    pc.extend_from_slice(&RectOpParams {
        x: 0.0, y: 0.0, w: 8.0, h: 8.0,
        r: 1.0, g: 0.0, b: 0.0, a: 1.0,
    }.to_bytes());
    fb.push(FrameOp::PushConstants, &pc).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    // ── Pass 2: sample atlas into screen via textured-rect ──────
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: screen_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();
    let tex_pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_TEXTURED_RECT);
    fb.push(FrameOp::BindPipeline, &tex_pipe.raw().to_le_bytes()).unwrap();
    let mut pc = vec![0u8; 4];
    pc.extend_from_slice(&TexturedRectOpParams {
        dst_x: 16.0, dst_y: 16.0, dst_w: 32.0, dst_h: 32.0,
        atlas_image_id: atlas_id.raw(),
        src_u0: 0.0, src_v0: 0.0, src_u1: 8.0, src_v1: 8.0,
        tint_r: 1.0, tint_g: 1.0, tint_b: 1.0, tint_a: 1.0,
    }.to_bytes());
    fb.push(FrameOp::PushConstants, &pc).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();
    thread::sleep(Duration::from_millis(50));

    // Verify pass 1's output: the atlas should be fully red.
    let atlas_pixels = sw_backend.read_image_pixels(atlas_id).expect("atlas pixels");
    assert_eq!(atlas_pixels[0], 255, "atlas R at (0,0)");
    assert_eq!(atlas_pixels[1], 0,   "atlas G at (0,0)");
    assert_eq!(atlas_pixels[2], 0,   "atlas B at (0,0)");

    // Verify pass 2's output: pixel (32, 32) inside the 16..48 dst
    // rect should be red (sampled from atlas).
    let screen_pixels = sw_backend.read_image_pixels(screen_id).expect("screen pixels");
    let centre = (32 * 64 + 32) * 4;
    assert_eq!(screen_pixels[centre + 0], 255, "screen R at centre");
    assert_eq!(screen_pixels[centre + 1], 0,   "screen G at centre");
    assert_eq!(screen_pixels[centre + 2], 0,   "screen B at centre");
    // Outside the dst rect (corner) should be the clear colour (black).
    let corner = (4 * 64 + 4) * 4;
    assert_eq!(screen_pixels[corner + 0], 0, "screen corner R (cleared)");

    // One submission, no dispatch failures despite two renderpasses.
    assert_eq!(sw_backend.submission_count(), 1);
    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn software_backend_renders_glyph_run_end_to_end() {
    // Build a 16×16 atlas containing two distinguishable "glyphs":
    //   - glyph A at (0,0)..(8,16): solid red premultiplied
    //   - glyph B at (8,0)..(16,16): solid green premultiplied
    // Draw a glyph_run that stamps A at run-origin+(8,8) and B at
    // run-origin+(24,8) into a 64×64 target. Verify both colours
    // land at expected pixel positions.
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, GlyphInstance, GlyphRunParams,
        BUILTIN_PIPELINE_GLYPH_RUN,
    };

    let sock = tmp_socket("sw_glyph");
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();

    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let atlas_mem = client.allocate_memory(16 * 16 * 4, MemoryUsage::ImageBacking).unwrap();
    let target_mem = client.allocate_memory(64 * 64 * 4, MemoryUsage::ImageBacking).unwrap();

    let atlas_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: atlas_mem.region_id,
        region_offset: 0,
        format: 37, width: 16, height: 16, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    let target_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: target_mem.region_id,
        region_offset: 0,
        format: 37, width: 64, height: 64, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();

    thread::sleep(Duration::from_millis(30));

    // Build the atlas pixels: left half red, right half green.
    let mut atlas = vec![0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let off = (y * 16 + x) * 4;
            if x < 8 {
                atlas[off + 0] = 255; atlas[off + 3] = 255;
            } else {
                atlas[off + 1] = 255; atlas[off + 3] = 255;
            }
        }
    }
    client.write_image(atlas_id, 16 * 4, atlas).unwrap();

    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: target_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();

    let pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_GLYPH_RUN);
    fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();

    let run = GlyphRunParams {
        color: [1.0, 1.0, 1.0, 1.0],
        atlas_image_id: atlas_id.raw(),
        origin: [10.0, 10.0],
        glyphs: vec![
            // Glyph A (red half), stamped at origin+(0,0) → (10,10).
            GlyphInstance { dx: 0.0, dy: 0.0, atlas_u: 0, atlas_v: 0, atlas_w: 8, atlas_h: 16 },
            // Glyph B (green half), stamped at origin+(16,0) → (26,10).
            GlyphInstance { dx: 16.0, dy: 0.0, atlas_u: 8, atlas_v: 0, atlas_w: 8, atlas_h: 16 },
        ],
    };
    let mut pc_body = vec![0u8; 4]; // stage_mask+offset+reserved
    pc_body.extend_from_slice(&run.to_bytes());
    fb.push(FrameOp::PushConstants, &pc_body).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();

    thread::sleep(Duration::from_millis(50));

    let pixels = sw_backend.read_image_pixels(target_id)
        .expect("target pixels");
    let at = |x: usize, y: usize| {
        let off = (y * 64 + x) * 4;
        (pixels[off], pixels[off+1], pixels[off+2], pixels[off+3])
    };

    // Inside red glyph (centre of (10,10)..(18,26)): (14, 18)
    assert_eq!(at(14, 18), (255, 0, 0, 255), "red glyph centre");
    // Inside green glyph (centre of (26,10)..(34,26)): (30, 18)
    assert_eq!(at(30, 18), (0, 255, 0, 255), "green glyph centre");
    // Between them (gap at x=20..25): should be cleared black.
    assert_eq!(at(22, 18), (0, 0, 0, 255), "gap pixel");

    assert_eq!(sw_backend.submission_count(), 1);
    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn shader_cache_warm_path_hit_after_upload() {
    // Listener configured with a real shader cache:
    //   - 1st connection: resolve misses, upload succeeds (cache populated).
    //   - 2nd connection (same listener): resolve HITS without re-upload.
    use aqueduct_gpu::backends::BackendId;
    use aqueduct_gpu_host::shader_cache::ShaderCache;

    let sock = tmp_socket("shader_cache");
    let cache_dir = {
        let mut p = std::env::temp_dir();
        p.push(format!("aqueduct-gpu-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    };
    let cache = Arc::new(ShaderCache::open(&cache_dir).unwrap());
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend).unwrap().with_shader_cache(cache.clone());
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let hash = [0x42; 32];
    let backend_id = BackendId::new(GpuVendor::Software, 0);

    // Build minimal valid SPIR-V header.
    let mut spv = Vec::with_capacity(20);
    spv.extend_from_slice(&0x07230203u32.to_le_bytes());
    spv.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    spv.extend_from_slice(&0u32.to_le_bytes());
    spv.extend_from_slice(&1u32.to_le_bytes());
    spv.extend_from_slice(&0u32.to_le_bytes());

    // ── Connection 1: resolve miss → upload → cache populated ────
    {
        let conn = Connection::connect(&sock).unwrap();
        let mut client = GpuClient::new(conn);
        client.handshake(ClientKind::FrescodRenderer).unwrap();

        let err = client.resolve_shader(hash, ShaderKind::SpirV, backend_id).unwrap_err();
        matches!(err, aqueduct_gpu_client::GpuClientError::ShaderResolveMissed { .. });

        let id = client.upload_shader(hash, ShaderKind::SpirV, backend_id, spv.clone()).unwrap();
        assert!(id.local_id() > 0);
    }
    // Give the cache write a beat to land.
    thread::sleep(Duration::from_millis(50));

    // ── Connection 2: resolve HITS via the shared cache ──────────
    {
        let conn = Connection::connect(&sock).unwrap();
        let mut client = GpuClient::new(conn);
        client.handshake(ClientKind::FrescodRenderer).unwrap();
        let id = client.resolve_shader(hash, ShaderKind::SpirV, backend_id)
            .expect("warm path should hit after prior upload");
        assert!(id.local_id() > 0);
    }

    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn shader_resolve_returns_miss_then_upload_succeeds() {
    use aqueduct_gpu::backends::BackendId;

    let sock = tmp_socket("shader");
    let backend = Arc::new(StubBackend::new());
    let listener = Listener::bind(&sock, backend).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let hash = [0x77; 32];
    let backend_id = BackendId::new(GpuVendor::Software, 0);

    // First: resolve misses (stub always misses).
    let err = client.resolve_shader(hash, ShaderKind::SpirV, backend_id).unwrap_err();
    matches!(err, aqueduct_gpu_client::GpuClientError::ShaderResolveMissed { .. });

    // Then: upload succeeds (stub accepts everything that passes
    // the structural validator). Build a minimal SPIR-V header:
    // magic, version 1.0, generator, bound, schema.
    let mut spv = Vec::with_capacity(20);
    spv.extend_from_slice(&0x07230203u32.to_le_bytes()); // SPIRV magic
    spv.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // 1.0
    spv.extend_from_slice(&0u32.to_le_bytes()); // generator
    spv.extend_from_slice(&1u32.to_le_bytes()); // bound
    spv.extend_from_slice(&0u32.to_le_bytes()); // schema

    let shader_id = client.upload_shader(
        hash, ShaderKind::SpirV, backend_id, spv,
    ).unwrap();
    assert!(shader_id.local_id() > 0);

    // Validator-reject path: a forbidden capability (PhysicalStorage-
    // BufferAddresses = 5347) must be rejected.
    let mut bad_spv = Vec::new();
    bad_spv.extend_from_slice(&0x07230203u32.to_le_bytes());
    bad_spv.extend_from_slice(&0x0001_0000u32.to_le_bytes());
    bad_spv.extend_from_slice(&0u32.to_le_bytes());
    bad_spv.extend_from_slice(&1u32.to_le_bytes());
    bad_spv.extend_from_slice(&0u32.to_le_bytes());
    // OpCapability instruction: word_count=2, opcode=17.
    bad_spv.extend_from_slice(&((2u32 << 16) | 17u32).to_le_bytes());
    bad_spv.extend_from_slice(&5347u32.to_le_bytes());
    let rej = client.upload_shader(hash, ShaderKind::SpirV, backend_id, bad_spv);
    assert!(rej.is_err(), "validator must reject buffer-device-address");

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn software_backend_scissor_no_clear_partial_redraw() {
    // Skip-hierarchy level 3: intra-window dirty rect.
    //
    // Pass 1 fills the entire 64×64 target cyan (clears + draws).
    // Pass 2 reopens the renderpass with BEGIN_RP_FLAG_NO_CLEAR and
    // a SetScissor restricting writes to the top-left 16×16, then
    // draws a magenta rect covering the whole image.
    //
    // After pass 2:
    // - pixels inside the 16×16 scissor must be magenta (overwritten),
    // - pixels outside must still be the cyan from pass 1.
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::payloads::ImageCreatePayload;
    use aqueduct_gpu::ids::{IdNamespace, ResourceId};
    use aqueduct_gpu_host::software::{
        BeginRenderPassBody, RectOpParams, SetScissorBody,
        BEGIN_RP_FLAG_NO_CLEAR, BUILTIN_PIPELINE_RECT,
    };

    let sock = tmp_socket("sw_scissor");
    let sw_backend = Arc::new(aqueduct_gpu_host::SoftwareBackend::new());
    let backend_for_listener: Arc<dyn aqueduct_gpu_host::Backend> = sw_backend.clone();
    let listener = Listener::bind(&sock, backend_for_listener).unwrap();
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let mem = client.allocate_memory(64 * 64 * 4, MemoryUsage::ImageBacking).unwrap();
    let image_id = client.create_image(ImageCreatePayload {
        image_id: ResourceId(0),
        backing_region: mem.region_id,
        region_offset: 0,
        format: 37, width: 64, height: 64, depth: 1,
        mip_levels: 1, array_layers: 1, usage: 0x07, samples: 1,
    }).unwrap();
    thread::sleep(Duration::from_millis(20));

    let rect_pipe = ResourceId::new(IdNamespace::Builtin, BUILTIN_PIPELINE_RECT);
    let fence = client.create_fence().unwrap();
    let mut fb = client.frame_builder();

    // Pass 1: clear-and-fill cyan, full image.
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: image_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: 0,
    }.to_bytes()).unwrap();
    fb.push(FrameOp::BindPipeline, &rect_pipe.raw().to_le_bytes()).unwrap();
    let cyan = RectOpParams {
        x: 0.0, y: 0.0, w: 64.0, h: 64.0,
        r: 0.0, g: 1.0, b: 1.0, a: 1.0,
    };
    let mut pc1 = vec![0u8; 4];
    pc1.extend_from_slice(&cyan.to_bytes());
    fb.push(FrameOp::PushConstants, &pc1).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    // Pass 2: no-clear + scissor to top-left 16×16, fill magenta.
    fb.push(FrameOp::BeginRenderPass, &BeginRenderPassBody {
        target_image_id: image_id.raw(),
        clear_color_rgba8: [0, 0, 0, 255],
        flags: BEGIN_RP_FLAG_NO_CLEAR,
    }.to_bytes()).unwrap();
    fb.push(FrameOp::SetScissor, &SetScissorBody {
        x: 0, y: 0, w: 16, h: 16,
    }.to_bytes()).unwrap();
    fb.push(FrameOp::BindPipeline, &rect_pipe.raw().to_le_bytes()).unwrap();
    let magenta = RectOpParams {
        x: 0.0, y: 0.0, w: 64.0, h: 64.0,
        r: 1.0, g: 0.0, b: 1.0, a: 1.0,
    };
    let mut pc2 = vec![0u8; 4];
    pc2.extend_from_slice(&magenta.to_bytes());
    fb.push(FrameOp::PushConstants, &pc2).unwrap();
    fb.push(FrameOp::Draw, &[0u8; 16]).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    client.submit_frame(fence, fb, 1).unwrap();
    let _ = client.wait_fence(fence, 1_000_000_000).unwrap();
    thread::sleep(Duration::from_millis(50));

    let pixels = sw_backend.read_image_pixels(image_id)
        .expect("SoftwareBackend should have pixels for the image");
    assert_eq!(pixels.len(), 64 * 64 * 4);

    // Inside scissor (e.g. pixel (8, 8)) → magenta (255, 0, 255, 255).
    let inside = ((8 * 64) + 8) * 4;
    assert_eq!(pixels[inside + 0], 255, "R inside scissor");
    assert_eq!(pixels[inside + 1],   0, "G inside scissor");
    assert_eq!(pixels[inside + 2], 255, "B inside scissor");
    assert_eq!(pixels[inside + 3], 255, "A inside scissor");

    // Just outside scissor (e.g. pixel (20, 20)) → cyan preserved.
    let outside = ((20 * 64) + 20) * 4;
    assert_eq!(pixels[outside + 0],   0, "R outside scissor (cyan preserved)");
    assert_eq!(pixels[outside + 1], 255, "G outside scissor");
    assert_eq!(pixels[outside + 2], 255, "B outside scissor");
    assert_eq!(pixels[outside + 3], 255, "A outside scissor");

    // Far corner — also should be cyan.
    let corner = ((60 * 64) + 60) * 4;
    assert_eq!(pixels[corner + 0],   0, "R far corner");
    assert_eq!(pixels[corner + 1], 255, "G far corner");
    assert_eq!(pixels[corner + 2], 255, "B far corner");

    assert_eq!(sw_backend.dispatch_failure_count(), 0);

    drop(client);
    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

/// Run by `shared_listener_refuses_other_uids` as another uid: try a
/// handshake on `AQUEDUCT_UID_TEST_SOCK`. Does nothing otherwise.
#[test]
fn uid_probe_helper() {
    let Some(sock) = std::env::var_os("AQUEDUCT_UID_TEST_SOCK") else { return };
    let ok = Connection::connect(&sock).ok()
        .map(GpuClient::new)
        .is_some_and(|mut c| c.handshake(ClientKind::FrescodRenderer).is_ok());
    assert!(!ok, "a peer with another uid got a session");
}

/// The shared listener serves only its own uid (other users go
/// through the broker's per-connection jails). Needs root to run a
/// peer as another uid; skips otherwise.
#[cfg(unix)]
#[test]
fn shared_listener_refuses_other_uids() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("skipping: needs root");
        return;
    }
    let dir = std::env::temp_dir().join(format!("aqueduct-uid-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let sock = dir.join("gpu.sock");
    let listener = Listener::bind(&sock, Arc::new(StubBackend::new())).unwrap();
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    // Open the socket up so only the uid check stands in the way.
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o666)).unwrap();
    thread::spawn(move || { let _ = listener.accept_loop(); });
    thread::sleep(Duration::from_millis(50));

    let st = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "uid_probe_helper", "--test-threads=1"])
        .env("AQUEDUCT_UID_TEST_SOCK", &sock)
        .uid(65534).gid(65534)
        .stdout(std::process::Stdio::null())
        .status().unwrap();
    assert!(st.success(), "other-uid peer was served (or the probe failed to run)");

    // Our own uid still gets a session.
    let mut c = GpuClient::new(Connection::connect(&sock).unwrap());
    c.handshake(ClientKind::FrescodRenderer).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Exercise the negotiated completion/rejection messages independently of a GPU.
#[test]
fn checked_compute_preserves_device_failure_and_fence_order() {
    use aqueduct_gpu::backends::BackendId;
    use aqueduct_gpu::ids::ResourceId;
    use aqueduct_gpu::payloads::{BufferCreatePayload, HandshakeResponse, PipelineKind};
    use aqueduct_gpu_host::{Backend, Session};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Completion(AtomicBool);
    impl Backend for Completion {
        fn identity(&self) -> BackendId { BackendId::new(GpuVendor::Software, 0) }
        fn caps(&self) -> u64 { HandshakeResponse::CAPS_CHECKED_COMPUTE }
        fn max_frame_bytes(&self) -> u32 { 4096 }
        fn max_fences_inflight(&self) -> u32 { 8 }
        fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] { [0; 32] }
        fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }
    let completion = Arc::new(Completion(AtomicBool::new(false)));
    let (app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let session = Session::new(Connection::wrap(worker).unwrap(), completion.clone());
    let worker = thread::spawn(move || session.run());
    let mut client = GpuClient::new(Connection::wrap(app).unwrap());
    client.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(client.checked_compute());

    let memory = client.allocate_memory(8, MemoryUsage::BufferBacking).unwrap();
    let req = BufferCreatePayload {
        buffer_id: ResourceId(0), backing_region: memory.region_id, region_offset: 0,
        size: 4, usage: 32,
    };
    assert!(client.create_buffer(BufferCreatePayload { region_offset: 5, ..req.clone() }).is_err());
    let buffer = client.create_buffer(req.clone()).unwrap();
    assert!(client.create_buffer(BufferCreatePayload { region_offset: 3, ..req.clone() }).is_err());
    let adjacent = client.create_buffer(BufferCreatePayload { region_offset: 4, ..req }).unwrap();
    client.destroy_buffer(adjacent).unwrap();
    assert!(client.write_buffer(buffer, 4, vec![1]).is_err());
    assert!(client.create_pipeline(PipelineKind::Graphics, vec![], vec![]).is_err());

    let fence = client.create_fence().unwrap();
    assert!(client.submit_frame(fence, client.frame_builder(), 1).is_err());
    assert!(!client.wait_fence(fence, 0).unwrap());
    completion.0.store(true, Ordering::SeqCst);
    client.submit_frame(fence, client.frame_builder(), 2).unwrap();
    assert!(client.wait_fence(fence, 0).unwrap());
    assert!(client.submit_frame(fence, client.frame_builder(), 2).is_err());

    // Memory, buffer and fence already occupy three slots. Fill the rest
    // through the wire, verify both allocation verbs refuse, then free a slot.
    for _ in 3..1024 { client.create_fence().unwrap(); }
    assert!(client.create_fence().is_err());
    assert!(client.allocate_memory(4, MemoryUsage::BufferBacking).is_err());
    client.destroy_fence(fence).unwrap();
    let extra = client.allocate_memory(4, MemoryUsage::BufferBacking).unwrap();
    client.destroy_memory(extra.region_id).unwrap();
    client.create_fence().unwrap();
    drop(client);
    worker.join().unwrap().unwrap();
}

#[test]
fn checked_graphics_reports_image_failure_and_prevents_backing_aliases() {
    use aqueduct_gpu::{backends::BackendId, ids::ResourceId, payloads::{HandshakeResponse as H, ImageCreatePayload, BufferCreatePayload}};
    use aqueduct_gpu_host::{Backend, Session};
    use std::os::unix::net::UnixStream;

    struct Targets;
    impl Backend for Targets {
        fn identity(&self) -> BackendId { BackendId::new(GpuVendor::Software, 0) }
        fn caps(&self) -> u64 { H::CAPS_CHECKED_COMPUTE | H::CAPS_CHECKED_GRAPHICS }
        fn max_frame_bytes(&self) -> u32 {4096}
        fn max_fences_inflight(&self) -> u32 {1}
        fn allocate_memory(&self, _:u64,_:u8) -> [u8;32] {[0;32]}
        fn submit_frame(&self,_:ResourceId,_:u64,_:&[u8]) -> bool {false}
        fn image_create_checked(&self,_:ResourceId,width:u32,_:u32) -> Result<(),String> {
            if width == 7 {Err("device could not allocate target".into())} else {Ok(())}
        }
    }
    let (app,worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s = Session::new(Connection::wrap(worker).unwrap(),Arc::new(Targets));
    let worker = thread::spawn(move || s.run());
    let mut c = GpuClient::new(Connection::wrap(app).unwrap());
    c.handshake(ClientKind::VulkanIcd).unwrap();
    assert!(c.checked_graphics());
    let mem = c.allocate_memory(256,MemoryUsage::BufferBacking).unwrap().region_id;
    let target = ImageCreatePayload {image_id:ResourceId(0),backing_region:mem,region_offset:0,
        format:37,width:8,height:8,depth:1,mip_levels:1,array_layers:1,usage:0x11,samples:1};
    let buffer = BufferCreatePayload {buffer_id:ResourceId(0),backing_region:mem,region_offset:0,size:4,usage:0x80};
    assert!(c.create_image(ImageCreatePayload{width:7,..target.clone()}).is_err());
    assert!(c.create_image(ImageCreatePayload{width:9,..target.clone()}).is_err());
    let image = c.create_image(target.clone()).unwrap();
    assert!(c.create_buffer(buffer.clone()).is_err());
    assert!(c.create_image(target.clone()).is_err());
    c.destroy_image(image).unwrap();
    let buf = c.create_buffer(buffer).unwrap();
    assert!(c.create_image(target.clone()).is_err());
    c.destroy_buffer(buf).unwrap();
    assert!(c.create_image(target).is_ok());
    drop(c);
    worker.join().unwrap().unwrap();
}

#[test]
fn wave_a_session_dispatches_bda_as_rt_and_full_graphics() {
    use aqueduct_gpu::{
        backends::BackendId,
        ids::ResourceId,
        payloads::{
            AccelerationStructureKind, AsBuildGeometryDesc, AsBuildSizesPayload,
            AsBuildSizesResponse, AsCreatePayload, BufferCreatePayload,
            HandshakeResponse as H, ImageCreatePayload, RtPipelineCreatePayload,
            RtShaderGroupDesc, RtShaderStageDesc, SamplerCreatePayload, ShaderKind,
        },
    };
    use aqueduct_gpu_host::{Backend, Session};
    use rspirv::binary::Assemble;
    use rspirv::dr::Builder;
    use rspirv::spirv::{
        AddressingModel, Capability, ExecutionModel, FunctionControl, MemoryModel, Word,
    };
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockWaveABackend {
        buffers: Mutex<HashSet<ResourceId>>,
        images: Mutex<HashSet<ResourceId>>,
        samplers: Mutex<HashSet<ResourceId>>,
        accel_structs: Mutex<HashSet<ResourceId>>,
        rt_pipelines: Mutex<HashSet<ResourceId>>,
    }

    impl Backend for MockWaveABackend {
        fn identity(&self) -> BackendId {
            BackendId::new(GpuVendor::Amd, 0x1201)
        }
        fn caps(&self) -> u64 {
            H::CAPS_COMPUTE
                | H::CAPS_SPIRV_UPLOAD
                | H::CAPS_CHECKED_COMPUTE
                | H::CAPS_CHECKED_GRAPHICS
                | H::CAPS_SHARE_SURFACE
                | H::CAPS_FULL_GRAPHICS
                | H::CAPS_BUFFER_DEVICE_ADDRESS
                | H::CAPS_RAY_QUERY
                | H::CAPS_RAY_TRACING_PIPELINE
        }
        fn max_frame_bytes(&self) -> u32 {
            64 << 10
        }
        fn max_fences_inflight(&self) -> u32 {
            1
        }
        fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
            [0; 32]
        }
        fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
            true
        }
        fn buffer_create_checked(&self, id: ResourceId, _: u64) -> Result<(), String> {
            self.buffers.lock().unwrap().insert(id);
            Ok(())
        }
        fn buffer_destroyed(&self, id: ResourceId) {
            self.buffers.lock().unwrap().remove(&id);
        }
        fn image_create_full(&self, id: ResourceId, req: &ImageCreatePayload) -> Result<(), String> {
            if req.width > 4096 || req.height > 4096 {
                return Err("extent too large".into());
            }
            self.images.lock().unwrap().insert(id);
            Ok(())
        }
        fn image_destroyed(&self, id: ResourceId) {
            self.images.lock().unwrap().remove(&id);
        }
        fn sampler_create_checked(
            &self,
            id: ResourceId,
            _req: &SamplerCreatePayload,
        ) -> Result<(), String> {
            self.samplers.lock().unwrap().insert(id);
            Ok(())
        }
        fn sampler_destroyed(&self, id: ResourceId) {
            self.samplers.lock().unwrap().remove(&id);
        }
        fn buffer_device_address(&self, id: ResourceId) -> Result<u64, String> {
            if self.buffers.lock().unwrap().contains(&id) {
                Ok(0x1_0000_0000 + u64::from(id.raw()) * 0x1000)
            } else {
                Err("unknown buffer".into())
            }
        }
        fn as_build_sizes(&self, req: &AsBuildSizesPayload) -> Result<AsBuildSizesResponse, String> {
            let prims: u64 = req
                .geometries
                .iter()
                .map(|g| u64::from(g.max_primitive_count))
                .sum();
            Ok(AsBuildSizesResponse {
                acceleration_structure_size: 4096 + prims * 256,
                update_scratch_size: 4096,
                build_scratch_size: 4096,
            })
        }
        fn as_create(&self, req: &AsCreatePayload) -> Result<u64, String> {
            if !self.buffers.lock().unwrap().contains(&req.buffer_id) {
                return Err("missing AS backing buffer".into());
            }
            self.accel_structs.lock().unwrap().insert(req.as_id);
            Ok(0x2_0000_0000 + u64::from(req.as_id.raw()) * 0x1000)
        }
        fn as_destroyed(&self, as_id: ResourceId) {
            self.accel_structs.lock().unwrap().remove(&as_id);
        }
        fn rt_pipeline_create(
            &self,
            req: &RtPipelineCreatePayload,
            stage_spirvs: &[Vec<u8>],
        ) -> Result<(), String> {
            assert_eq!(req.stages.len(), stage_spirvs.len());
            self.rt_pipelines.lock().unwrap().insert(req.pipeline_id);
            Ok(())
        }
        fn rt_shader_group_handles(
            &self,
            pipeline_id: ResourceId,
            first_group: u32,
            group_count: u32,
        ) -> Result<(Vec<u8>, u32), String> {
            if !self.rt_pipelines.lock().unwrap().contains(&pipeline_id) {
                return Err("unknown RT pipeline".into());
            }
            let mut out = vec![0u8; (group_count as usize) * 32];
            for i in 0..group_count {
                let off = (i as usize) * 32;
                out[off..off + 4].copy_from_slice(&(first_group + i).to_le_bytes());
            }
            Ok((out, 32))
        }
        fn pipeline_destroyed(&self, id: ResourceId) {
            self.rt_pipelines.lock().unwrap().remove(&id);
        }
        fn share_surface_token(&self, image_id: ResourceId, _purpose: &str) -> Result<[u8; 32], String> {
            if !self.images.lock().unwrap().contains(&image_id) {
                return Err("unknown share image".into());
            }
            let mut tok = [0u8; 32];
            tok[0..4].copy_from_slice(&image_id.raw().to_le_bytes());
            tok[4] = 0xAA;
            Ok(tok)
        }
    }

    let backend = Arc::new(MockWaveABackend::default());
    let (app, worker) = UnixStream::pair().unwrap();
    app.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let session = Session::new(Connection::wrap(worker).unwrap(), backend.clone());
    let join = thread::spawn(move || session.run());

    let mut client = GpuClient::new(Connection::wrap(app).unwrap());
    let bid = {
        let info = client.handshake(ClientKind::VulkanIcd).unwrap();
        info.backend
    };
    assert!(client.full_graphics());
    assert!(client.buffer_device_address());
    assert!(client.ray_query());
    assert!(client.ray_tracing_pipeline());

    // 1. Image (>64x64 + D32_SFLOAT), Sampler, Share Surface
    let mem = client.allocate_memory(256 * 256 * 4, MemoryUsage::Staging).unwrap().region_id;
    let img = client
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: mem,
            region_offset: 0,
            format: 126, // D32_SFLOAT
            width: 256,
            height: 256,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x20,
            samples: 1,
        })
        .unwrap();
    let tok = client.share_surface(img, "scanout").unwrap();
    assert_eq!(tok[4], 0xAA);
    let samp = client
        .create_sampler(SamplerCreatePayload {
            sampler_id: ResourceId(0),
            min_filter: 1,
            mag_filter: 1,
            mip_filter: 0,
            address_modes: [2, 2, 2],
            max_anisotropy: 1.0,
            min_lod: 0.0,
            max_lod: 0.0,
            compare_enable: 0,
            compare_op: 0,
            lod_bias: 0.0,
            border_color: 0,
            unnormalized_coords: 0,
            non_seamless_cube_map: false,
        })
        .unwrap();
    client.destroy_sampler(samp).unwrap();
    client.destroy_image(img).unwrap();

    // 2. BDA + AS sizes + AS create/destroy
    let buf = client
        .create_buffer(BufferCreatePayload {
            buffer_id: ResourceId(0),
            backing_region: mem,
            region_offset: 0,
            size: 8192,
            usage: 0x83,
        })
        .unwrap();
    let va = client.get_buffer_device_address(buf).unwrap();
    assert!(va >= 0x1_0000_0000);
    assert_eq!(client.get_buffer_device_address(ResourceId(999_999)).unwrap(), 0);
    assert!(matches!(
        client.recv_event(None).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));

    let sz = client
        .get_as_build_sizes(AsBuildSizesPayload {
            kind: AccelerationStructureKind::BottomLevel,
            build_flags: 0,
            build_type: 1,
            geometries: vec![AsBuildGeometryDesc {
                geometry_type: 0,
                flags: 1,
                max_primitive_count: 4,
                max_vertex: 6,
                vertex_format: 106,
                index_type: u32::MAX,
            }],
        })
        .unwrap();
    assert_eq!(sz.acceleration_structure_size, 4096 + 4 * 256);

    let as_resp = client
        .create_acceleration_structure(AsCreatePayload {
            as_id: ResourceId(0),
            buffer_id: buf,
            offset: 0,
            size: sz.acceleration_structure_size,
            kind: AccelerationStructureKind::BottomLevel,
            create_flags: 0,
        })
        .unwrap();
    assert!(as_resp.device_address >= 0x2_0000_0000);
    client.destroy_acceleration_structure(as_resp.as_id).unwrap();

    // 3. RT SPIR-V upload + pipeline create + shader group handles
    let make_rt_spv = |model: ExecutionModel| -> Vec<u8> {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.capability(Capability::RayTracingKHR);
        b.extension("SPV_KHR_ray_tracing");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let fn_t = b.type_function(void, []);
        let f = b.begin_function(void, None, FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(model, f, "main", &[] as &[Word]);
        b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect()
    };
    let hash = |d: &[u8]| -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(d);
        h.finalize().into()
    };
    let rg = make_rt_spv(ExecutionModel::RayGenerationKHR);
    let ms = make_rt_spv(ExecutionModel::MissKHR);
    let rg_id = client.upload_shader(hash(&rg), ShaderKind::SpirV, bid, rg).unwrap();
    let ms_id = client.upload_shader(hash(&ms), ShaderKind::SpirV, bid, ms).unwrap();

    let rt_pipe = client
        .create_rt_pipeline(RtPipelineCreatePayload {
            pipeline_id: ResourceId(0),
            flags: 0,
            stages: vec![
                RtShaderStageDesc {
                    stage: 0,
                    shader_id: rg_id,
                    entry_point: "main".into(),
                    spec_overrides: vec![],
                },
                RtShaderStageDesc {
                    stage: 3,
                    shader_id: ms_id,
                    entry_point: "main".into(),
                    spec_overrides: vec![],
                },
            ],
            groups: vec![
                RtShaderGroupDesc {
                    group_type: 0,
                    general_shader: 0,
                    closest_hit_shader: u32::MAX,
                    any_hit_shader: u32::MAX,
                    intersection_shader: u32::MAX,
                },
                RtShaderGroupDesc {
                    group_type: 0,
                    general_shader: 1,
                    closest_hit_shader: u32::MAX,
                    any_hit_shader: u32::MAX,
                    intersection_shader: u32::MAX,
                },
            ],
            max_ray_recursion_depth: 1,
            state_blob: vec![],
            robust_buffer_access: false,
        })
        .unwrap();
    let handles = client.get_rt_shader_group_handles(rt_pipe, 0, 2).unwrap();
    assert_eq!(handles.handle_size, 32);
    assert_eq!(handles.handles.len(), 64);
    assert_eq!(&handles.handles[32..36], &1u32.to_le_bytes());

    client.destroy_pipeline(rt_pipe).unwrap();
    client.destroy_buffer(buf).unwrap();
    drop(client);
    join.join().unwrap().unwrap();
}

#[test]
fn session_security_regressions_isolation_cleanup_and_validation() {
    use aqueduct::envelope::flag;
    use aqueduct_gpu::{
        backends::BackendId,
        ids::{IdNamespace, ResourceId},
        opcodes::*,
        payloads::{
            AccelerationStructureKind, AsCreatePayload, BufferCreatePayload,
            HandshakeResponse as H, ImageCreatePayload, MemoryUsage, PipelineCreatePayload,
            PipelineKind, PresentPayload, SamplerCreatePayload, ShaderKind, ShaderUploadPayload,
            ShaderUploadResponse,
        },
        Tier2PipelineStateBlob, VertexAttributeDesc, VertexBindingDesc, VertexFormat,
        VertexInputState,
    };
    use aqueduct_gpu_host::{Backend, Session, StubBackend};
    use rspirv::binary::Assemble;
    use rspirv::dr::Builder;
    use rspirv::spirv::{AddressingModel, Capability, ExecutionModel, MemoryModel, Word};
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[derive(Default)]
    struct SharedMockBackend {
        caps: u64,
        buffers: Mutex<HashSet<ResourceId>>,
        images: Mutex<HashSet<ResourceId>>,
        samplers: Mutex<HashSet<ResourceId>>,
        pipelines: Mutex<HashSet<ResourceId>>,
        accel_structs: Mutex<HashSet<ResourceId>>,
        presents: AtomicUsize,
        pipeline_created_calls: AtomicUsize,
    }

    impl Backend for SharedMockBackend {
        fn identity(&self) -> BackendId {
            BackendId::new(GpuVendor::Amd, 0x1201)
        }
        fn caps(&self) -> u64 {
            self.caps
        }
        fn max_frame_bytes(&self) -> u32 {
            64 << 10
        }
        fn max_fences_inflight(&self) -> u32 {
            1
        }
        fn allocate_memory(&self, _: u64, _: u8) -> [u8; 32] {
            [0; 32]
        }
        fn submit_frame(&self, _: ResourceId, _: u64, _: &[u8]) -> bool {
            true
        }
        fn image_created(&self, id: ResourceId, _: u32, _: u32) {
            self.images.lock().unwrap().insert(id);
        }
        fn image_create_full(&self, id: ResourceId, _: &ImageCreatePayload) -> Result<(), String> {
            self.images.lock().unwrap().insert(id);
            Ok(())
        }
        fn image_destroyed(&self, id: ResourceId) {
            self.images.lock().unwrap().remove(&id);
        }
        fn buffer_created(&self, id: ResourceId, _: u64) {
            self.buffers.lock().unwrap().insert(id);
        }
        fn buffer_create_checked(&self, id: ResourceId, _: u64) -> Result<(), String> {
            self.buffers.lock().unwrap().insert(id);
            Ok(())
        }
        fn buffer_destroyed(&self, id: ResourceId) {
            self.buffers.lock().unwrap().remove(&id);
        }
        fn sampler_created(
            &self, id: ResourceId, _: u8, _: u8, _: u8, _: [u8; 3], _: f32, _: f32, _: f32, _: u8, _: u32,
        ) {
            self.samplers.lock().unwrap().insert(id);
        }
        fn sampler_destroyed(&self, id: ResourceId) {
            self.samplers.lock().unwrap().remove(&id);
        }
        fn pipeline_created(&self, id: ResourceId, _: &[u8], _: &[u8]) {
            self.pipeline_created_calls.fetch_add(1, Ordering::SeqCst);
            self.pipelines.lock().unwrap().insert(id);
        }
        fn register_graphics_pipeline(
            &self, id: ResourceId, _: &[u8], _: &[u8], _: &Tier2PipelineStateBlob,
        ) -> Result<(), String> {
            self.pipeline_created_calls.fetch_add(1, Ordering::SeqCst);
            self.pipelines.lock().unwrap().insert(id);
            Ok(())
        }
        fn pipeline_destroyed(&self, id: ResourceId) {
            self.pipelines.lock().unwrap().remove(&id);
        }
        fn as_create(&self, req: &AsCreatePayload) -> Result<u64, String> {
            self.accel_structs.lock().unwrap().insert(req.as_id);
            Ok(0x2_0000_0000 + u64::from(req.as_id.raw()) * 0x1000)
        }
        fn as_destroyed(&self, as_id: ResourceId) {
            self.accel_structs.lock().unwrap().remove(&as_id);
        }
        fn present(&self, _: ResourceId, _: u64, _: u64) {
            self.presents.fetch_add(1, Ordering::SeqCst);
        }
    }

    // 1. Cross-session isolation + Bundle namespace rejection + AS/buffer lifetime + cleanup on non-GPU class
    let backend = Arc::new(SharedMockBackend {
        caps: H::CAPS_COMPUTE
            | H::CAPS_SPIRV_UPLOAD
            | H::CAPS_CHECKED_COMPUTE
            | H::CAPS_CHECKED_GRAPHICS
            | H::CAPS_FULL_GRAPHICS
            | H::CAPS_BUFFER_DEVICE_ADDRESS
            | H::CAPS_RAY_QUERY
            | H::CAPS_RAY_TRACING_PIPELINE,
        ..Default::default()
    });

    let (app1, worker1) = UnixStream::pair().unwrap();
    app1.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s1 = Session::new(Connection::wrap(worker1).unwrap(), backend.clone());
    let j1 = thread::spawn(move || s1.run());
    let mut c1 = GpuClient::new(Connection::wrap(app1).unwrap());
    c1.handshake(ClientKind::VulkanIcd).unwrap();

    let mem1 = c1.allocate_memory(65536, MemoryUsage::Staging).unwrap().region_id;
    let buf1 = c1
        .create_buffer(BufferCreatePayload {
            buffer_id: ResourceId(0),
            backing_region: mem1,
            region_offset: 0,
            size: 4096,
            usage: 0x83,
        })
        .unwrap();
    let img_mem1 = c1.allocate_memory(16384, MemoryUsage::ImageBacking).unwrap().region_id;
    let img1 = c1
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: img_mem1,
            region_offset: 0,
            format: 37,
            width: 16,
            height: 16,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x11,
            samples: 1,
        })
        .unwrap();
    let samp1 = c1
        .create_sampler(SamplerCreatePayload {
            sampler_id: ResourceId(0),
            min_filter: 0,
            mag_filter: 0,
            mip_filter: 0,
            address_modes: [2, 2, 2],
            max_anisotropy: 1.0,
            min_lod: 0.0,
            max_lod: 0.0,
            compare_enable: 0,
            compare_op: 0,
            lod_bias: 0.0,
            border_color: 0,
            unnormalized_coords: 0,
            non_seamless_cube_map: false,
        })
        .unwrap();
    let as1 = c1
        .create_acceleration_structure(AsCreatePayload {
            as_id: ResourceId(0),
            buffer_id: buf1,
            offset: 0,
            size: 2048,
            kind: AccelerationStructureKind::BottomLevel,
            create_flags: 0,
        })
        .unwrap()
        .as_id;

    // Overlapping AS creation in same buffer must fail!
    let overlap_as = c1
        .create_acceleration_structure(AsCreatePayload {
            as_id: ResourceId(0),
            buffer_id: buf1,
            offset: 1024,
            size: 1024,
            kind: AccelerationStructureKind::BottomLevel,
            create_flags: 0,
        })
        .unwrap();
    assert_eq!(overlap_as.device_address, 0);
    assert!(matches!(
        c1.recv_event(None).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));

    // Destroying buf1 while as1 still references it must be rejected!
    c1.destroy_buffer(buf1).unwrap();
    assert!(matches!(
        c1.recv_event(Some(Duration::from_secs(2))).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));
    assert!(backend.buffers.lock().unwrap().contains(&buf1));

    // Undersized backing memory and buffer-aliasing image must fail on CAPS_FULL_GRAPHICS!
    let tiny_mem = c1.allocate_memory(1, MemoryUsage::ImageBacking).unwrap().region_id;
    assert!(c1
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: tiny_mem,
            region_offset: 0,
            format: 37,
            width: 64,
            height: 64,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x11,
            samples: 1,
        })
        .is_err());
    assert!(c1
        .create_image(ImageCreatePayload {
            image_id: ResourceId(0),
            backing_region: mem1,
            region_offset: 0,
            format: 37,
            width: 16,
            height: 16,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x11,
            samples: 1,
        })
        .is_err());

    // Session 2 tries to destroy or present Session 1's resources -> fail closed!
    let (app2, worker2) = UnixStream::pair().unwrap();
    app2.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s2 = Session::new(Connection::wrap(worker2).unwrap(), backend.clone());
    let j2 = thread::spawn(move || s2.run());
    let mut c2 = GpuClient::new(Connection::wrap(app2).unwrap());
    c2.handshake(ClientKind::VulkanIcd).unwrap();

    c2.present(img1, 1, 1).unwrap();
    assert!(matches!(
        c2.recv_event(Some(Duration::from_secs(2))).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));
    assert_eq!(backend.presents.load(Ordering::SeqCst), 0);

    c2.destroy_image(img1).unwrap();
    c2.destroy_buffer(buf1).unwrap();
    c2.destroy_sampler(samp1).unwrap();
    c2.destroy_acceleration_structure(as1).unwrap();
    // Sync roundtrip on c2 to ensure destroy messages were processed
    let _ = c2.allocate_memory(4096, MemoryUsage::Staging).unwrap();
    assert!(backend.images.lock().unwrap().contains(&img1));
    assert!(backend.buffers.lock().unwrap().contains(&buf1));
    assert!(backend.samplers.lock().unwrap().contains(&samp1));
    assert!(backend.accel_structs.lock().unwrap().contains(&as1));

    // Bundle namespace rejected on client *_CREATE
    let bundle_id = ResourceId::new(IdNamespace::Bundle(2), 1);
    assert!(c2
        .create_image(ImageCreatePayload {
            image_id: bundle_id,
            backing_region: img_mem1,
            region_offset: 0,
            format: 37,
            width: 8,
            height: 8,
            depth: 1,
            mip_levels: 1,
            array_layers: 1,
            usage: 0x11,
            samples: 1,
        })
        .is_err());

    drop(c2);
    j2.join().unwrap().unwrap();

    // Closing c1 via unexpected opcode_class (!= CLASS_GPU) must still run cleanup()!
    let (raw_app1, _) = (c1, ());
    drop(raw_app1);
    j1.join().unwrap().unwrap();
    assert!(backend.images.lock().unwrap().is_empty());
    assert!(backend.buffers.lock().unwrap().is_empty());
    assert!(backend.samplers.lock().unwrap().is_empty());
    assert!(backend.accel_structs.lock().unwrap().is_empty());

    // Verify cleanup specifically on opcode_class != CLASS_GPU exit path using raw Connection
    let (app3, worker3) = UnixStream::pair().unwrap();
    app3.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s3 = Session::new(Connection::wrap(worker3).unwrap(), backend.clone());
    let j3 = thread::spawn(move || s3.run());
    {
        let mut c3 = GpuClient::new(Connection::wrap(app3.try_clone().unwrap()).unwrap());
        c3.handshake(ClientKind::VulkanIcd).unwrap();
        let m3 = c3.allocate_memory(16384, MemoryUsage::ImageBacking).unwrap().region_id;
        let i3 = c3
            .create_image(ImageCreatePayload {
                image_id: ResourceId(0),
                backing_region: m3,
                region_offset: 0,
                format: 37,
                width: 8,
                height: 8,
                depth: 1,
                mip_levels: 1,
                array_layers: 1,
                usage: 0x11,
                samples: 1,
            })
            .unwrap();
        assert!(backend.images.lock().unwrap().contains(&i3));
        std::mem::forget(c3); // keep underlying fd alive via app3
    }
    let mut raw_conn = Connection::wrap(app3).unwrap();
    raw_conn.send_message(0xFF, 0x0001, 0, &[]).unwrap();
    j3.join().unwrap().unwrap();
    assert!(backend.images.lock().unwrap().is_empty());

    // 2. Non-checked backend: Pipeline state_blob validation, shader max_bytes, and ValidatorOptions cap gating
    let stub = Arc::new(StubBackend::new());
    let (app4, worker4) = UnixStream::pair().unwrap();
    app4.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s4 = Session::new(Connection::wrap(worker4).unwrap(), stub.clone());
    let j4 = thread::spawn(move || s4.run());
    let mut c4 = GpuClient::new(Connection::wrap(app4).unwrap());
    let stub_id = c4.handshake(ClientKind::FrescodRenderer).unwrap().backend;

    // RayQuery SPIR-V must be rejected when backend lacks CAPS_RAY_QUERY!
    let rq_spv = {
        let mut b = Builder::new();
        b.capability(Capability::Shader);
        b.capability(Capability::RayQueryKHR);
        b.extension("SPV_KHR_ray_query");
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let fn_t = b.type_function(void, []);
        let f = b.begin_function(void, None, rspirv::spirv::FunctionControl::NONE, fn_t).unwrap();
        b.begin_block(None).unwrap();
        b.ret().unwrap();
        b.end_function().unwrap();
        b.entry_point(ExecutionModel::GLCompute, f, "main", &[] as &[Word]);
        b.module().assemble().into_iter().flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
    };
    let rq_hash: [u8; 32] = Sha256::digest(&rq_spv).into();
    assert!(c4.upload_shader(rq_hash, ShaderKind::SpirV, stub_id, rq_spv.clone()).is_err());

    // Oversized shader (>16 MiB) rejected on non-checked backend too
    let oversized = vec![0u8; (16 * 1024 * 1024) + 4];
    let ov_hash: [u8; 32] = Sha256::digest(&oversized).into();
    assert!(c4.upload_shader(ov_hash, ShaderKind::SpirV, stub_id, oversized).is_err());

    // Invalid compute/graphics state_blob and invalid vertex_input rejected cleanly!
    assert!(c4
        .create_pipeline(PipelineKind::Compute, vec![], vec![0xFF, 0xFF, 0xFF])
        .is_ok());
    assert!(matches!(
        c4.recv_event(Some(Duration::from_secs(2))).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));

    let bad_gfx_blob = postcard::to_stdvec(&Tier2PipelineStateBlob {
        vertex_input: VertexInputState {
            bindings: vec![VertexBindingDesc {
                binding: 0,
                stride: 4,
                per_instance: false,
            }],
            attributes: vec![VertexAttributeDesc {
                location: 0,
                binding: 0,
                format: VertexFormat::R32g32b32a32Sfloat, // 16B > stride 4!
                offset: 0,
            }],
        },
        ..Default::default()
    })
    .unwrap();
    let shared_mock2 = Arc::new(SharedMockBackend {
        caps: H::CAPS_COMPUTE | H::CAPS_SPIRV_UPLOAD | H::CAPS_RAY_QUERY,
        ..Default::default()
    });
    let (app5, worker5) = UnixStream::pair().unwrap();
    app5.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s5 = Session::new(Connection::wrap(worker5).unwrap(), shared_mock2.clone());
    let j5 = thread::spawn(move || s5.run());
    let mut c5 = GpuClient::new(Connection::wrap(app5).unwrap());
    let m2_id = c5.handshake(ClientKind::VulkanIcd).unwrap().backend;
    // RayQuery succeeds when CAPS_RAY_QUERY is set
    assert!(c5.upload_shader(rq_hash, ShaderKind::SpirV, m2_id, rq_spv).is_ok());
    // Invalid vertex_input must NOT call pipeline_created or insert pipeline!
    c5.create_pipeline(PipelineKind::Graphics, vec![], bad_gfx_blob).unwrap();
    assert!(matches!(
        c5.recv_event(Some(Duration::from_secs(2))).unwrap(),
        Some(aqueduct_gpu_client::GpuEvent::ValidationErr(_))
    ));
    assert_eq!(shared_mock2.pipeline_created_calls.load(Ordering::SeqCst), 0);

    // Unused imports keep compiler quiet in test
    let _ = (OP_GPU_SHADER_UPLOAD, flag::RESPONSE_EXPECTED, ShaderUploadPayload {
        bytecode_hash: [0; 32], kind: ShaderKind::SpirV, backend: stub_id, bytecode: vec![],
    }, ShaderUploadResponse {
        bytecode_hash: [0; 32], shader_id: None, diagnostic: String::new(),
    }, PipelineCreatePayload {
        pipeline_id: ResourceId(1), kind: PipelineKind::Compute, shaders: vec![], state_blob: vec![],
    }, PresentPayload {
        image_id: ResourceId(1), surface_id: 0, frame_id: 0,
    });

    drop(c4);
    drop(c5);
    j4.join().unwrap().unwrap();
    j5.join().unwrap().unwrap();
}
