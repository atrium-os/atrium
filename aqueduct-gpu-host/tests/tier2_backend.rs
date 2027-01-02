//! End-to-end test: Tier2Backend renders a registered
//! Tier-2 fragment shader into a backend-owned image and
//! the resulting pixels match the shader's expected output.

use std::path::PathBuf;
use std::sync::Arc;

use aqueduct_gpu::ids::{IdNamespace, ResourceId};
use aqueduct_gpu_host::{Backend, Tier2Backend, Tier2Registry};
use atrium_spv_loader::LoaderConfig;
use tempfile::TempDir;

fn locate_compile_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("ATRIUM_SPV_COMPILE") {
        let p = PathBuf::from(p);
        assert!(p.exists(),
            "ATRIUM_SPV_COMPILE binary not found at {}", p.display());
        return p;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("atrium-spv-compile");
            if sibling.exists() {
                return sibling;
            }
        }
    }
    // Sibling crate's own target dir, found from this crate's
    // manifest dir (robust to cargo's build-dir layout).
    let mut p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.push("atrium-spv-compile");
    p.push("target");
    p.push("debug");
    p.push("atrium-spv-compile");
    assert!(p.exists(),
        "atrium-spv-compile binary not found at {}", p.display());
    p
}

fn build_constant_color_spirv(rgba: [f32; 4]) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, Capability, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let vec4_f32 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4_f32);
    let cs: Vec<_> = rgba.iter()
        .map(|x| b.constant_bit32(f32_ty, x.to_bits())).collect();
    let color = b.constant_composite(vec4_f32, cs);
    let out = b.variable(ptr_out_vec4, None, StorageClass::Output, None);
    b.decorate(out, rspirv::spirv::Decoration::Location,
               vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

#[test]
fn tier2_backend_runs_fragment_shader_into_image() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry.clone());

    // Register a 64×32 image.
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0x1000);
    backend.image_created(image_id, 64, 32);

    // Register a constant-colour fragment shader.
    let expected = [0.1f32, 0.8, 0.2, 1.0];
    let spirv = build_constant_color_spirv(expected);
    let shader_id = registry.register(&spirv).expect("register");

    // Run it into the image.
    backend.run_fragment_shader_into(image_id, shader_id, &[], &[])
        .expect("run_fragment_shader_into");

    // Read back the pixels.
    let pixels = backend.read_image_pixels(image_id)
        .expect("image must be registered");
    assert_eq!(pixels.len(), 64 * 32 * 4);
    let eq = |v: f32| (v * 255.0 + 0.5) as u8;
    let expected_u8 = [eq(expected[0]), eq(expected[1]),
                       eq(expected[2]), eq(expected[3])];
    for px in pixels.chunks_exact(4) {
        assert_eq!(px, &expected_u8[..],
            "pixel {px:?} != {expected_u8:?}");
    }
}

#[test]
fn tier2_backend_image_destroyed_drops_storage() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0x2000);
    backend.image_created(image_id, 16, 16);
    assert!(backend.read_image_pixels(image_id).is_some());
    backend.image_destroyed(image_id);
    assert!(backend.read_image_pixels(image_id).is_none());
}

#[test]
fn tier2_backend_submit_frame_runs_bound_shader() {
    use aqueduct_gpu::frame::FrameBuilder;
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry.clone());

    // Set up: 8×4 image + shader + bind pipeline → shader.
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0x4000);
    backend.image_created(image_id, 8, 4);
    let expected = [0.7f32, 0.2, 0.5, 1.0];
    let spirv = build_constant_color_spirv(expected);
    let shader_id = registry.register(&spirv).unwrap();
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0x4001);
    backend.bind_pipeline(pipeline_id, shader_id);

    // Build a frame stream: Begin RP → BindPipeline → End RP.
    let mut fb = FrameBuilder::new(1024);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    // Submit. Pre-submit the image should be zeros.
    let pre = backend.read_image_pixels(image_id).unwrap();
    assert!(pre.iter().all(|b| *b == 0), "pre-submit must be cleared");

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x4002);
    let signalled = backend.submit_frame(fence, 1, fb.as_bytes());
    assert!(signalled);

    // Post-submit: every pixel should be the shader colour.
    let post = backend.read_image_pixels(image_id).unwrap();
    let eq = |v: f32| (v * 255.0 + 0.5) as u8;
    let exp_u8 = [eq(expected[0]), eq(expected[1]),
                  eq(expected[2]), eq(expected[3])];
    for px in post.chunks_exact(4) {
        assert_eq!(px, &exp_u8[..],
            "post-submit pixel {px:?} != expected {exp_u8:?}");
    }
}

#[test]
fn tier2_backend_submit_frame_no_bound_pipeline_leaves_image_unchanged() {
    use aqueduct_gpu::frame::FrameBuilder;
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0x5000);
    backend.image_created(image_id, 4, 4);

    let mut fb = FrameBuilder::new(1024);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x5002);
    backend.submit_frame(fence, 1, fb.as_bytes());

    // No bound pipeline → no shader fired → image still cleared.
    let pixels = backend.read_image_pixels(image_id).unwrap();
    assert!(pixels.iter().all(|b| *b == 0));
}

/// End-to-end wire integration: shader upload + pipeline
/// create + submit_frame all flow through a real Listener
/// + Session, and the Tier2Backend ends up with the right
/// pipeline → shader binding. We assert via the backend's
/// own state (the wire doesn't yet have a read-pixels op).
#[test]
fn session_pipeline_create_auto_binds_tier2_shader() {
    use std::thread;
    use std::time::{Duration, Instant};

    use aqueduct::Connection;
    use aqueduct_gpu::ClientKind;
    use aqueduct_gpu::backends::{BackendId, GpuVendor};
    use aqueduct_gpu::payloads::{PipelineKind, ShaderKind};
    use aqueduct_gpu_client::GpuClient;
    use aqueduct_gpu_host::{Backend, Listener};

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Arc::new(Tier2Backend::new(registry.clone()));
    let backend_dyn: Arc<dyn Backend> = backend.clone();

    let sock_dir = TempDir::new().unwrap();
    let sock = sock_dir.path().join("tier2-session.sock");

    // Listener::bind synchronously binds and listens on the Unix socket before
    // spawning accept_loop, so connect below is immediately valid.
    let listener = Listener::bind(&sock, backend_dyn)
        .unwrap()
        .with_tier2_registry(registry.clone());
    let server_thread = thread::spawn(move || { let _ = listener.accept_loop(); });

    // Build a fragment shader the registry can compile.
    let spirv = build_constant_color_spirv([0.9, 0.1, 0.4, 1.0]);
    let mut hash = [0u8; 32];
    {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(&spirv);
        hash.copy_from_slice(&h.finalize());
    }
    let backend_id = BackendId::new(GpuVendor::Software, 2);

    // Connection 1: handshake, upload shader, create pipeline.
    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();

    let shader_id = client.upload_shader(
        hash, ShaderKind::SpirV, backend_id, spirv.clone()).unwrap();
    // Pipeline shaders = [vertex, fragment]; we'll use the
    // same id for both — the upload was a fragment shader,
    // and only the fragment slot matters for Tier-2 auto-
    // bind right now.
    let pipeline_id = client.create_pipeline(
        PipelineKind::Graphics,
        vec![shader_id, shader_id],
        vec![],
    ).unwrap();

    // Wait deterministically (bounded poll) for the session thread to finish
    // processing OP_GPU_PIPELINE_CREATE and bind the Tier-2 shader.
    drop(client);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !backend.has_pipeline_shader(pipeline_id) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for session pipeline_create auto-bind of {pipeline_id:?}",
        );
        thread::sleep(Duration::from_millis(1));
    }

    // The backend's pipeline_shaders map now holds the binding;
    // confirm by calling submit_frame in this thread on the same
    // backend handle and verifying pixel output.
    let image_id = aqueduct_gpu::ids::ResourceId::new(
        aqueduct_gpu::ids::IdNamespace::IcdRuntime, 0xA002);
    backend.image_created(image_id, 4, 4);

    use aqueduct_gpu::frame::FrameBuilder;
    use aqueduct_gpu::opcodes::FrameOp;
    let mut fb = FrameBuilder::new(1024);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = aqueduct_gpu::ids::ResourceId::new(
        aqueduct_gpu::ids::IdNamespace::IcdRuntime, 0xA003);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let r = (0.9 * 255.0 + 0.5) as u8;
    let g = (0.1 * 255.0 + 0.5) as u8;
    let b = (0.4 * 255.0 + 0.5) as u8;
    assert_eq!(&pixels[..4], &[r, g, b, 255],
        "session pipeline_create must auto-bind the Tier-2 shader");

    let _ = server_thread;
    let _ = std::fs::remove_file(&sock);
}

#[test]
fn tier2_backend_submit_frame_counts() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);
    assert_eq!(backend.submission_count(), 0);
    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x3000);
    let signalled = backend.submit_frame(fence, 1, &[]);
    assert!(signalled);
    assert_eq!(backend.submission_count(), 1);
}

#[test]
fn tier2_backend_buffer_storage_roundtrip() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);

    let buf_id = ResourceId::new(IdNamespace::IcdRuntime, 0xB001);
    backend.buffer_created(buf_id, 64);

    // Initial read sees zeroed bytes.
    let got = backend.read_buffer_bytes(buf_id).unwrap();
    assert_eq!(got.len(), 64);
    assert!(got.iter().all(|&b| b == 0));

    // Inline write at offset 8.
    backend.buffer_write_bytes(buf_id, 8, &[0xAA, 0xBB, 0xCC, 0xDD]).unwrap();
    let got = backend.read_buffer_bytes(buf_id).unwrap();
    assert_eq!(&got[8..12], &[0xAA, 0xBB, 0xCC, 0xDD]);
    assert!(got[..8].iter().all(|&b| b == 0));
    assert!(got[12..].iter().all(|&b| b == 0));

    // Out-of-range write rejected.
    let r = backend.buffer_write_bytes(buf_id, 60, &[0; 8]);
    assert!(r.is_err(), "write past end must error: {:?}", r);

    // Unknown-buffer write rejected.
    let other = ResourceId::new(IdNamespace::IcdRuntime, 0xBEEF);
    let r = backend.buffer_write_bytes(other, 0, &[1, 2, 3]);
    assert!(r.is_err(), "write to unknown buffer must error");

    // Destroy frees the storage.
    backend.buffer_destroyed(buf_id);
    assert!(backend.read_buffer_bytes(buf_id).is_none());
}

#[test]
fn tier2_backend_buffer_oversize_rejected() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);

    let buf_id = ResourceId::new(IdNamespace::IcdRuntime, 0xB002);
    // 1 GiB > 256 MiB cap: silently rejected (logged, not registered).
    backend.buffer_created(buf_id, 1 << 30);
    assert!(backend.read_buffer_bytes(buf_id).is_none());
}

#[test]
fn tier2_backend_draw_walker_increments_draw_count() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));

    let spirv = build_constant_color_spirv([0.2, 0.3, 0.4, 1.0]);
    let shader_id = registry.register(&spirv).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id   = ResourceId::new(IdNamespace::IcdRuntime, 0xD001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xD002);
    let vbuf_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xD003);
    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline(pipeline_id, shader_id);
    backend.bind_layout(pipeline_id, aqueduct_gpu::VertexInputState {
        bindings: vec![aqueduct_gpu::VertexBindingDesc {
            binding: 0, stride: 4, per_instance: false,
        }],
        attributes: vec![aqueduct_gpu::VertexAttributeDesc {
            location: 0, binding: 0,
            format: aqueduct_gpu::VertexFormat::R32Sfloat, offset: 0,
        }],
    });
    backend.buffer_created(vbuf_id, 256);

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 6, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xD004);
    backend.submit_frame(fence, 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 2);
    assert_eq!(backend.draws_skipped(), 0);
}

#[test]
fn tier2_backend_draw_without_pipeline_skipped() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder};
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);

    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xD101);
    backend.image_created(image_id, 4, 4);

    let mut fb = FrameBuilder::new(1024);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xD102);
    backend.submit_frame(fence, 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 0);
    assert_eq!(backend.draws_skipped(), 1);
}

#[test]
fn tier2_backend_legacy_fullscreen_path_still_fires() {
    // BindPipeline followed by EndRenderPass with NO Draw
    // must still fire the legacy fullscreen FS fill (pre-D.3
    // wire-format shape used by integration tests).
    use aqueduct_gpu::frame::FrameBuilder;
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let expected = [0.7, 0.2, 0.5, 1.0];
    let spirv = build_constant_color_spirv(expected);
    let shader_id = registry.register(&spirv).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xD201);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xD202);
    backend.image_created(image_id, 2, 2);
    backend.bind_pipeline(pipeline_id, shader_id);

    let mut fb = FrameBuilder::new(1024);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xD203);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let r = (expected[0] * 255.0 + 0.5) as u8;
    let g = (expected[1] * 255.0 + 0.5) as u8;
    let b = (expected[2] * 255.0 + 0.5) as u8;
    assert_eq!(&pixels[..4], &[r, g, b, 255]);
    assert_eq!(backend.draw_count(), 0);
}

#[test]
fn tier2_backend_dispatch_assembles_vertex_bytes() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let spirv = build_constant_color_spirv([0.1, 0.2, 0.3, 1.0]);
    let shader_id = registry.register(&spirv).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xE001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xE002);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0xE003);
    backend.image_created(image_id, 4, 4);
    backend.bind_pipeline(pipeline_id, shader_id);

    // Two attributes per vertex: vec3 position @0, vec2 uv @1.
    // Stride = 12 + 8 = 20 bytes; D.4 packs densely in
    // location order so packed_stride == 20 too.
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 20, per_instance: false,
        }],
        attributes: vec![
            VertexAttributeDesc {
                location: 0, binding: 0,
                format: VertexFormat::R32g32b32Sfloat, offset: 0,
            },
            VertexAttributeDesc {
                location: 1, binding: 0,
                format: VertexFormat::R32g32Sfloat, offset: 12,
            },
        ],
    });

    // 3 vertices: (pos=(1,2,3), uv=(0.5,0.25)),
    //              (pos=(4,5,6), uv=(0.75,0.0)),
    //              (pos=(7,8,9), uv=(1.0,1.0)).
    let mut src = Vec::<u8>::with_capacity(60);
    let verts: [(f32,f32,f32,f32,f32); 3] = [
        (1.0, 2.0, 3.0, 0.5, 0.25),
        (4.0, 5.0, 6.0, 0.75, 0.0),
        (7.0, 8.0, 9.0, 1.0, 1.0),
    ];
    for (x,y,z,u,v) in verts {
        src.extend_from_slice(&x.to_le_bytes());
        src.extend_from_slice(&y.to_le_bytes());
        src.extend_from_slice(&z.to_le_bytes());
        src.extend_from_slice(&u.to_le_bytes());
        src.extend_from_slice(&v.to_le_bytes());
    }
    backend.buffer_created(vbuf_id, src.len() as u64);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xE004);
    backend.submit_frame(fence, 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1);
    let asm = backend.last_assembled_vertices().expect("vertices assembled");
    assert_eq!(asm.vertex_count, 3);
    assert_eq!(asm.stride, 20);
    assert_eq!(asm.attribute_offsets, vec![0, 12, 20]);
    assert_eq!(asm.bytes.len(), 60);

    // Decode each vertex and verify it round-trips.
    for (i, (x, y, z, u, v)) in verts.iter().enumerate() {
        let base = i * 20;
        let gx = f32::from_le_bytes(asm.bytes[base..base+4].try_into().unwrap());
        let gy = f32::from_le_bytes(asm.bytes[base+4..base+8].try_into().unwrap());
        let gz = f32::from_le_bytes(asm.bytes[base+8..base+12].try_into().unwrap());
        let gu = f32::from_le_bytes(asm.bytes[base+12..base+16].try_into().unwrap());
        let gv = f32::from_le_bytes(asm.bytes[base+16..base+20].try_into().unwrap());
        assert_eq!((gx,gy,gz,gu,gv), (*x,*y,*z,*u,*v),
                   "vertex {i} mismatch");
    }
}

#[test]
fn tier2_backend_dispatch_first_vertex_offset() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let spirv = build_constant_color_spirv([0.0, 0.0, 0.0, 1.0]);
    let shader_id = registry.register(&spirv).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xE101);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xE102);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0xE103);
    backend.image_created(image_id, 4, 4);
    backend.bind_pipeline(pipeline_id, shader_id);
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 4, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32Sfloat, offset: 0,
        }],
    });

    // 5 vertices with values [0, 10, 20, 30, 40].
    let mut src = Vec::<u8>::with_capacity(20);
    for i in 0..5 {
        src.extend_from_slice(&((i as f32) * 10.0).to_le_bytes());
    }
    backend.buffer_created(vbuf_id, src.len() as u64);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    // Draw vertices [2..5) -- expect 20, 30, 40.
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 2, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xE104);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let asm = backend.last_assembled_vertices().unwrap();
    assert_eq!(asm.vertex_count, 3);
    assert_eq!(asm.stride, 4);
    let v0 = f32::from_le_bytes(asm.bytes[0..4].try_into().unwrap());
    let v1 = f32::from_le_bytes(asm.bytes[4..8].try_into().unwrap());
    let v2 = f32::from_le_bytes(asm.bytes[8..12].try_into().unwrap());
    assert_eq!((v0, v1, v2), (20.0, 30.0, 40.0));
}

// ---- D.5: hello-triangle end-to-end through the wire ----

fn build_passthrough_vs_d5() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);

    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);

    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);

    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3  = b.type_pointer(None, StorageClass::Input, vec3);

    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let c_zero  = b.constant_bit32(i32_ty, 0u32);
    let c_one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());

    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let pos = b.load(vec3, None, in_pos, None, vec![]).unwrap();
    let x = b.composite_extract(f32_ty, None, pos, vec![0]).unwrap();
    let y = b.composite_extract(f32_ty, None, pos, vec![1]).unwrap();
    let z = b.composite_extract(f32_ty, None, pos, vec![2]).unwrap();
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, c_one_f]).unwrap();
    let dst = b.access_chain(ptr_out_vec4, None, pv_var, vec![c_zero]).unwrap();
    b.store(dst, pos4, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, pv_var]);

    let words: Vec<u32> = b.module().assemble();
    let mut bytes = Vec::with_capacity(words.len() * 4);
    for w in words { bytes.extend_from_slice(&w.to_le_bytes()); }
    bytes
}

/// `gl_Position = vec4(pos + extra, 1)`, `pos` at Location 0 and `extra`
/// (a vec3) at Location `at`.
fn build_vs_pos_plus_location(at: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32_ty = b.type_float(32, None);
    let i32_ty = b.type_int(32, 1);
    let vec3 = b.type_vector(f32_ty, 3);
    let vec4 = b.type_vector(f32_ty, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![vec4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn,
        vec![rspirv::dr::Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset,
        vec![rspirv::dr::Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_vec4 = b.type_pointer(None, StorageClass::Output, vec4);
    let ptr_in_vec3 = b.type_pointer(None, StorageClass::Input, vec3);
    let in_pos = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_pos, Decoration::Location, vec![rspirv::dr::Operand::LiteralBit32(0)]);
    let in_extra = b.variable(ptr_in_vec3, None, StorageClass::Input, None);
    b.decorate(in_extra, Decoration::Location, vec![rspirv::dr::Operand::LiteralBit32(at)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let c_zero = b.constant_bit32(i32_ty, 0u32);
    let c_one_f = b.constant_bit32(f32_ty, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let pos = b.load(vec3, None, in_pos, None, vec![]).unwrap();
    let extra = b.load(vec3, None, in_extra, None, vec![]).unwrap();
    let sum = b.f_add(vec3, None, pos, extra).unwrap();
    let x = b.composite_extract(f32_ty, None, sum, vec![0]).unwrap();
    let y = b.composite_extract(f32_ty, None, sum, vec![1]).unwrap();
    let z = b.composite_extract(f32_ty, None, sum, vec![2]).unwrap();
    let pos4 = b.composite_construct(vec4, None, vec![x, y, z, c_one_f]).unwrap();
    let dst = b.access_chain(ptr_out_vec4, None, pv_var, vec![c_zero]).unwrap();
    b.store(dst, pos4, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_pos, in_extra, pv_var]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A vertex shader input the pipeline gives no attribute reads zeros,
/// and an attribute the shader does not read is dropped: vertices are
/// packed to the shader's own input layout. Packed by the pipeline's
/// attributes instead, the shader's Location 8 would read the unread
/// Location 1 attribute and the next vertex's bytes (past the last
/// vertex's record, memory the daemon never wrote).
#[test]
fn tier2_backend_an_input_without_an_attribute_reads_zeros() {
    for at in [8, 15] {
        let (asm, pixels, draws) = draw_pos_plus_location(at);
        assert_eq!(draws, 1, "Location {at}: the draw was skipped");
        let asm = asm.expect("vertices assembled");
        assert_eq!((asm.stride, asm.attribute_offsets.clone()), (24, vec![0, 12, 24]),
            "packed to the shader's inputs: vec3 at Location 0, vec3 at Location {at}");
        // Three vertices and one zeroed record after the last.
        assert_eq!(asm.bytes.len(), 4 * 24, "Location {at}: a guard record follows the last vertex");
        for v in 0..3 {
            assert!(asm.bytes[v * 24 + 12..v * 24 + 24].iter().all(|&b| b == 0),
                "vertex {v}: Location {at} reads {:?}", &asm.bytes[v * 24 + 12..v * 24 + 24]);
        }
        assert!(asm.bytes[72..].iter().all(|&b| b == 0), "guard record");
        // The triangle is where its positions alone put it.
        let px = |x: usize, y: usize| { let i = (y * 8 + x) * 4; [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]] };
        for (x, y) in [(2, 2), (4, 2), (3, 3), (4, 4)] {
            assert_eq!(px(x, y), [255, 51, 51, 255], "Location {at}: inside ({x},{y})");
        }
        for (x, y) in [(0, 0), (7, 7), (4, 0)] {
            assert_eq!(px(x, y), [0, 0, 0, 0], "Location {at}: outside ({x},{y})");
        }
    }
}

/// A vertex shader input at a Location past what the driver offers
/// (`maxVertexInputAttributes` = 16) is refused: the draw is skipped and
/// nothing is assembled for it.
#[test]
fn tier2_backend_an_input_past_the_last_location_refuses_the_draw() {
    let (_, pixels, draws) = draw_pos_plus_location(16);
    assert_eq!(draws, 0, "a draw with an input at Location 16 ran");
    assert!(pixels.iter().all(|&b| b == 0), "the refused draw wrote pixels");
}

/// Draws the hello triangle with `build_vs_pos_plus_location(at)`, a
/// pipeline giving Location 0 (position) and an unread vec2 at Location
/// 1: what was assembled, the 8x8 pixels, and how many draws ran.
fn draw_pos_plus_location(at: u32) -> (Option<aqueduct_gpu_host::tier2_backend::AssembledVertices>, Vec<u8>, u64) {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_vs_pos_plus_location(at)).expect("vs");
    let fs_id = registry.register(&build_constant_color_spirv([1.0, 0.2, 0.2, 1.0]))
        .expect("fs");
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xF051);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF052);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0xF053);
    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    // Position at Location 0 and a vec2 at Location 1 the shader does not
    // read; nothing at Location 8.
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc { binding: 0, stride: 20, per_instance: false }],
        attributes: vec![
            VertexAttributeDesc { location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0 },
            VertexAttributeDesc { location: 1, binding: 0, format: VertexFormat::R32g32Sfloat, offset: 12 },
        ],
    });
    let mut src = Vec::<u8>::new();
    for v in [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]] {
        for f in v.into_iter().chain([5.0, 5.0]) { src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, src.len() as u64);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vbuf_id.raw(), offset: 0 }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF054), 1, fb.as_bytes());
    (backend.last_assembled_vertices(), backend.read_image_pixels(image_id).unwrap(), backend.draw_count())
}

#[test]
fn tier2_backend_d5_hello_triangle_through_wire() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));

    let vs_id = registry.register(&build_passthrough_vs_d5()).expect("vs");
    let fs_id = registry.register(&build_constant_color_spirv([1.0, 0.2, 0.2, 1.0]))
        .expect("fs");
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xF001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF002);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0xF003);

    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });

    // Same NDC triangle as rasterizer_r1_hello_triangle.
    let mut src = Vec::<u8>::with_capacity(36);
    for v in [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]] {
        for f in v { src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, 36);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xF004);
    backend.submit_frame(fence, 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1);

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    let red = [255u8, 51, 51, 255];

    // Interior pixels of the same triangle the rasterizer
    // unit test verified.
    assert_eq!(px(2, 2), red, "inside (2,2): {:?}", px(2, 2));
    assert_eq!(px(4, 2), red, "inside (4,2): {:?}", px(4, 2));
    assert_eq!(px(3, 3), red, "inside (3,3): {:?}", px(3, 3));
    assert_eq!(px(4, 4), red, "inside (4,4): {:?}", px(4, 4));

    // Outside pixels stay at cleared (0,0,0,0).
    assert_eq!(px(0, 0), [0, 0, 0, 0]);
    assert_eq!(px(7, 7), [0, 0, 0, 0]);
    assert_eq!(px(4, 0), [0, 0, 0, 0]);
}

#[test]
fn tier2_backend_d6_depth_test_rejects_farther_fragments() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        Tier2DepthState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));

    // Same VS, two FSs (red, blue), two pipelines with
    // identical depth + layout state. Triangle 1 (red) draws
    // at z=0.3; triangle 2 (blue) draws at z=0.7 covering the
    // same pixels. With LESS depth test, triangle 2's pixels
    // fail (0.7 < 0.3 false), so pixels stay red.
    let vs_id      = registry.register(&build_passthrough_vs_d5()).expect("vs");
    let fs_red_id  = registry.register(&build_constant_color_spirv([1.0, 0.0, 0.0, 1.0])).unwrap();
    let fs_blue_id = registry.register(&build_constant_color_spirv([0.0, 0.0, 1.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x10001);
    let pipe_red_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x10002);
    let pipe_blue_id = ResourceId::new(IdNamespace::IcdRuntime, 0x10003);
    let vbuf_red_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x10004);
    let vbuf_blue_id = ResourceId::new(IdNamespace::IcdRuntime, 0x10005);
    backend.image_created(image_id, 8, 8);

    let layout = VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    };
    let depth_on = Some(Tier2DepthState {
        test_enable: true, write_enable: true, ..Default::default()
    });

    for (pipe, fs) in [(pipe_red_id, fs_red_id), (pipe_blue_id, fs_blue_id)] {
        backend.bind_pipeline_vs(pipe, vs_id);
        backend.bind_pipeline(pipe, fs);
        backend.bind_layout(pipe, layout.clone());
        backend.bind_raster_state(pipe, depth_on, None, &[], None, Default::default(), None, false);
    }

    // Same NDC triangle at two different z values.
    fn write_triangle(buf: &mut Vec<u8>, z: f32) {
        for v in [[-0.5_f32, -0.5, z], [0.5, -0.5, z], [0.0, 0.5, z]] {
            for f in v { buf.extend_from_slice(&f.to_le_bytes()); }
        }
    }
    let mut red_src = Vec::new();
    write_triangle(&mut red_src, 0.3);
    let mut blue_src = Vec::new();
    write_triangle(&mut blue_src, 0.7);
    backend.buffer_created(vbuf_red_id,  36);
    backend.buffer_created(vbuf_blue_id, 36);
    backend.buffer_write_bytes(vbuf_red_id,  0, &red_src).unwrap();
    backend.buffer_write_bytes(vbuf_blue_id, 0, &blue_src).unwrap();

    let mut fb = FrameBuilder::new(8192);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    // Red first @ z=0.3.
    fb.push(FrameOp::BindPipeline, &pipe_red_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_red_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    // Blue second @ z=0.7 -- must lose to depth-test.
    fb.push(FrameOp::BindPipeline, &pipe_blue_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_blue_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x10006);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    // Interior pixels must still be red (255, 0, 0, 255),
    // proving the deeper blue draw was rejected by depth test.
    assert_eq!(px(3, 3), [255, 0, 0, 255], "(3,3) = {:?}", px(3, 3));
    assert_eq!(px(4, 3), [255, 0, 0, 255], "(4,3) = {:?}", px(4, 3));
    assert_eq!(px(4, 4), [255, 0, 0, 255], "(4,4) = {:?}", px(4, 4));
}

#[test]
fn tier2_backend_d6_depth_disabled_means_later_wins() {
    // Control: same setup but depth disabled => later (blue)
    // draw wins, proving the D.6 plumbing is actually
    // depth-test-conditional rather than always-on.
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id      = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_red_id  = registry.register(&build_constant_color_spirv([1.0, 0.0, 0.0, 1.0])).unwrap();
    let fs_blue_id = registry.register(&build_constant_color_spirv([0.0, 0.0, 1.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x11001);
    let pipe_red_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x11002);
    let pipe_blue_id = ResourceId::new(IdNamespace::IcdRuntime, 0x11003);
    let vbuf_red_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x11004);
    let vbuf_blue_id = ResourceId::new(IdNamespace::IcdRuntime, 0x11005);
    backend.image_created(image_id, 8, 8);

    let layout = VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    };
    for (pipe, fs) in [(pipe_red_id, fs_red_id), (pipe_blue_id, fs_blue_id)] {
        backend.bind_pipeline_vs(pipe, vs_id);
        backend.bind_pipeline(pipe, fs);
        backend.bind_layout(pipe, layout.clone());
        backend.bind_raster_state(pipe, None, None, &[], None, Default::default(), None, false); // depth OFF
    }

    let mut red_src = Vec::new();
    let mut blue_src = Vec::new();
    for v in [[-0.5_f32, -0.5, 0.3], [0.5, -0.5, 0.3], [0.0, 0.5, 0.3]] {
        for f in v { red_src.extend_from_slice(&f.to_le_bytes()); }
    }
    for v in [[-0.5_f32, -0.5, 0.7], [0.5, -0.5, 0.7], [0.0, 0.5, 0.7]] {
        for f in v { blue_src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_red_id,  36);
    backend.buffer_created(vbuf_blue_id, 36);
    backend.buffer_write_bytes(vbuf_red_id,  0, &red_src).unwrap();
    backend.buffer_write_bytes(vbuf_blue_id, 0, &blue_src).unwrap();

    let mut fb = FrameBuilder::new(8192);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push(FrameOp::BindPipeline, &pipe_red_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_red_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::BindPipeline, &pipe_blue_id.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_blue_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x11006);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    // Blue wins because depth test is off and blue was last.
    assert_eq!(px(3, 3), [0, 0, 255, 255], "(3,3) = {:?}", px(3, 3));
    assert_eq!(px(4, 4), [0, 0, 255, 255], "(4,4) = {:?}", px(4, 4));
}

#[test]
fn tier2_backend_d7_multi_primitive_quad_in_one_draw() {
    // Draw{vertex_count: 6} as two triangles (a quad covering
    // the full 8x8 image), to prove the walker iterates all
    // tri_count primitives in a single Draw record.
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_id = registry.register(&build_constant_color_spirv([0.0, 1.0, 0.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0x12001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0x12002);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x12003);
    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });

    // Full-screen NDC quad as 2 triangles (6 vertices):
    //   tri 1: (-1,-1), (1,-1), (-1, 1)
    //   tri 2: (1,-1), (1, 1), (-1, 1)
    let mut src = Vec::<u8>::new();
    let verts = [
        [-1.0f32, -1.0, 0.0], [ 1.0, -1.0, 0.0], [-1.0,  1.0, 0.0],
        [ 1.0,    -1.0, 0.0], [ 1.0,  1.0, 0.0], [-1.0,  1.0, 0.0],
    ];
    for v in verts { for f in v { src.extend_from_slice(&f.to_le_bytes()); } }
    backend.buffer_created(vbuf_id, 72);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 6, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x12004);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let green = [0u8, 255, 0, 255];
    // Every pixel of the 8x8 should be green (the quad covers
    // the whole NDC space). If only one triangle ran the
    // diagonal pixels on the wrong side would be cleared.
    for y in 0..8 {
        for x in 0..8 {
            let i = (y * 8 + x) * 4;
            assert_eq!(&pixels[i..i+4], &green[..],
                "pixel ({x},{y}) = {:?}", &pixels[i..i+4]);
        }
    }
}

#[test]
fn tier2_backend_d8_draw_indexed_uint16_hello_triangle() {
    use aqueduct_gpu::frame::{
        BindIndexBufCmd, BindVertexBufCmd, DrawIndexedCmd, FrameBuilder,
        IndexType, SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));

    let vs_id = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_id = registry.register(&build_constant_color_spirv([1.0, 0.2, 0.2, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0x13001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0x13002);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x13003);
    let ibuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x13004);
    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });

    // Same NDC vertices as the D.5 hello-triangle, but with
    // an extra unused vertex at the front to prove indices
    // are honoured (not just sequential).
    let mut vsrc = Vec::<u8>::new();
    for v in [
        [9.0_f32, 9.0, 9.0],     // index 0: dummy, never referenced
        [-0.5,   -0.5, 0.0],     // index 1
        [ 0.5,   -0.5, 0.0],     // index 2
        [ 0.0,    0.5, 0.0],     // index 3
    ] {
        for f in v { vsrc.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, vsrc.len() as u64);
    backend.buffer_write_bytes(vbuf_id, 0, &vsrc).unwrap();

    // uint16 index buffer: [1, 2, 3] -- skip the dummy.
    let idx: [u16; 3] = [1, 2, 3];
    let isrc: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
    backend.buffer_created(ibuf_id, isrc.len() as u64);
    backend.buffer_write_bytes(ibuf_id, 0, &isrc).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_bind_index_buf(BindIndexBufCmd {
        buffer_id: ibuf_id.raw(), index_type: IndexType::Uint16, offset: 0,
    }).unwrap();
    fb.push_draw_indexed(DrawIndexedCmd {
        index_count: 3, instance_count: 1, first_index: 0,
        vertex_offset: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x13005);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    let red = [255u8, 51, 51, 255];
    assert_eq!(px(2, 2), red);
    assert_eq!(px(4, 2), red);
    assert_eq!(px(3, 3), red);
    assert_eq!(px(4, 4), red);
    assert_eq!(px(0, 0), [0, 0, 0, 0]);
    assert_eq!(px(7, 7), [0, 0, 0, 0]);
}

#[test]
fn tier2_backend_d8_draw_indexed_uint32_with_vertex_offset() {
    use aqueduct_gpu::frame::{
        BindIndexBufCmd, BindVertexBufCmd, DrawIndexedCmd, FrameBuilder,
        IndexType, SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        VertexAttributeDesc, VertexBindingDesc, VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_id = registry.register(&build_constant_color_spirv([0.2, 0.2, 1.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0x14001);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0x14002);
    let vbuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x14003);
    let ibuf_id     = ResourceId::new(IdNamespace::IcdRuntime, 0x14004);
    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    backend.bind_layout(pipeline_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });

    // Real triangle at vertex slots 5..7. Indices = [0, 1, 2]
    // + vertex_offset = 5 -> slots 5, 6, 7.
    let mut vsrc = Vec::<u8>::new();
    // Slots 0..4: dummies.
    for _ in 0..5 {
        for f in [9.0_f32, 9.0, 9.0] {
            vsrc.extend_from_slice(&f.to_le_bytes());
        }
    }
    for v in [[-0.5_f32, -0.5, 0.0], [0.5, -0.5, 0.0], [0.0, 0.5, 0.0]] {
        for f in v { vsrc.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, vsrc.len() as u64);
    backend.buffer_write_bytes(vbuf_id, 0, &vsrc).unwrap();

    let idx: [u32; 3] = [0, 1, 2];
    let isrc: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
    backend.buffer_created(ibuf_id, isrc.len() as u64);
    backend.buffer_write_bytes(ibuf_id, 0, &isrc).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
    }).unwrap();
    fb.push_bind_index_buf(BindIndexBufCmd {
        buffer_id: ibuf_id.raw(), index_type: IndexType::Uint32, offset: 0,
    }).unwrap();
    fb.push_draw_indexed(DrawIndexedCmd {
        index_count: 3, instance_count: 1, first_index: 0,
        vertex_offset: 5, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x14005);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let blue = [51u8, 51, 255, 255];
    let i = (3 * 8 + 3) * 4;
    assert_eq!(&pixels[i..i+4], &blue[..], "(3,3) = {:?}", &pixels[i..i+4]);
}

#[test]
fn tier2_backend_present_invokes_callback() {
    use std::sync::Mutex as StdMutex;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);

    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0x20001);
    backend.image_created(image_id, 4, 4);

    // Capture all (surface_id, w, h, frame_id, first_4_pixel_bytes)
    // tuples the callback receives.
    let captured: Arc<StdMutex<Vec<(u64, u32, u32, u64, [u8; 4])>>> =
        Arc::new(StdMutex::new(Vec::new()));
    let captured_cb = captured.clone();
    backend.set_present_callback(Box::new(move |surface_id, frame| {
        let mut head = [0u8; 4];
        head.copy_from_slice(&frame.pixels[..4]);
        captured_cb.lock().unwrap().push((
            surface_id, frame.width, frame.height, frame.frame_id, head,
        ));
    }));

    backend.present(image_id, 999, 7);
    backend.present(image_id, 999, 8);
    backend.present(image_id, 1000, 9);

    let got = captured.lock().unwrap().clone();
    assert_eq!(got.len(), 3, "callback should fire once per present");
    assert_eq!(got[0].0, 999); assert_eq!(got[0].3, 7);
    assert_eq!(got[1].0, 999); assert_eq!(got[1].3, 8);
    assert_eq!(got[2].0, 1000); assert_eq!(got[2].3, 9);
    for (_, w, h, _, _) in &got {
        assert_eq!(*w, 4);
        assert_eq!(*h, 4);
    }

    // Clear hook -> further presents don't append.
    backend.clear_present_callback();
    backend.present(image_id, 999, 10);
    assert_eq!(captured.lock().unwrap().len(), 3,
        "callback should not fire after clear");

    // last_presented_frame still tracks (callback is push, the
    // accessor is the pull mirror).
    let f = backend.last_presented_frame(999).unwrap();
    assert_eq!(f.frame_id, 10);
}

#[test]
fn tier2_backend_present_skips_callback_when_image_missing() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);

    let fired = Arc::new(std::sync::Mutex::new(0u32));
    let fired_cb = fired.clone();
    backend.set_present_callback(Box::new(move |_, _| {
        *fired_cb.lock().unwrap() += 1;
    }));

    // Image was never registered -- present should warn-and-skip.
    let bogus = ResourceId::new(IdNamespace::IcdRuntime, 0x20099);
    backend.present(bogus, 5, 1);

    assert_eq!(*fired.lock().unwrap(), 0,
        "callback must not fire for a present whose source image is unknown");
}

#[test]
fn tier2_backend_depth_attachment_persists_across_draws() {
    use aqueduct_gpu::frame::{
        BindDepthAttachmentCmd, BindVertexBufCmd, DrawCmd, FrameBuilder,
        SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        Tier2DepthState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_passthrough_vs_d5()).expect("vs");
    let fs_red  = registry.register(&build_constant_color_spirv([1.0, 0.0, 0.0, 1.0])).unwrap();
    let fs_blue = registry.register(&build_constant_color_spirv([0.0, 0.0, 1.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let color_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x40001);
    let depth_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x40002);
    let pipe_red  = ResourceId::new(IdNamespace::IcdRuntime, 0x40003);
    let pipe_blue = ResourceId::new(IdNamespace::IcdRuntime, 0x40004);
    let vbuf_red  = ResourceId::new(IdNamespace::IcdRuntime, 0x40005);
    let vbuf_blue = ResourceId::new(IdNamespace::IcdRuntime, 0x40006);

    backend.image_created(color_id, 8, 8);
    backend.register_depth_image(depth_id, 8, 8);

    let layout = VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    };
    let depth_on = Some(Tier2DepthState {
        test_enable: true, write_enable: true, ..Default::default()
    });
    for (pipe, fs) in [(pipe_red, fs_red), (pipe_blue, fs_blue)] {
        backend.bind_pipeline_vs(pipe, vs_id);
        backend.bind_pipeline(pipe, fs);
        backend.bind_layout(pipe, layout.clone());
        backend.bind_raster_state(pipe, depth_on, None, &[], None, Default::default(), None, false);
    }

    // Red @ z=0.3 first, blue @ z=0.7 second.  LESS depth
    // test makes blue lose: red pixels stay AND the depth
    // image's pixels reflect z=0.3 in the triangle's interior.
    let mut red_src = Vec::new();
    let mut blue_src = Vec::new();
    for v in [[-0.5_f32, -0.5, 0.3], [0.5, -0.5, 0.3], [0.0, 0.5, 0.3]] {
        for f in v { red_src.extend_from_slice(&f.to_le_bytes()); }
    }
    for v in [[-0.5_f32, -0.5, 0.7], [0.5, -0.5, 0.7], [0.0, 0.5, 0.7]] {
        for f in v { blue_src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_red,  36);
    backend.buffer_created(vbuf_blue, 36);
    backend.buffer_write_bytes(vbuf_red,  0, &red_src).unwrap();
    backend.buffer_write_bytes(vbuf_blue, 0, &blue_src).unwrap();

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&color_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push_bind_depth_attachment(BindDepthAttachmentCmd {
        image_id: depth_id.raw(), clear_value: 1.0,
    }).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    // Red @ z=0.3
    fb.push(FrameOp::BindPipeline, &pipe_red.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_red.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    // Blue @ z=0.7 -- loses to depth test
    fb.push(FrameOp::BindPipeline, &pipe_blue.raw().to_le_bytes()).unwrap();
    fb.push_bind_vertex_buf(BindVertexBufCmd {
        binding: 0, buffer_id: vbuf_blue.raw(), offset: 0,
    }).unwrap();
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x40007);
    backend.submit_frame(fence, 1, fb.as_bytes());

    // Color: interior pixels stay red (blue rejected by depth).
    let pixels = backend.read_image_pixels(color_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]]
    };
    assert_eq!(px(3, 3), [255, 0, 0, 255]);
    assert_eq!(px(4, 4), [255, 0, 0, 255]);

    // Depth image was written: interior pixels show z=0.3
    // (the red draw's value), background pixels still at the
    // BindDepthAttachment's clear_value (1.0).
    let depth = backend.read_depth_image_pixels(depth_id).unwrap();
    let dz = |x: usize, y: usize| -> f32 { depth[y * 8 + x] };
    assert!((dz(3, 3) - 0.3).abs() < 1e-5,
            "(3,3) depth = {}, expected 0.3", dz(3, 3));
    assert!((dz(4, 4) - 0.3).abs() < 1e-5,
            "(4,4) depth = {}, expected 0.3", dz(4, 4));
    assert!((dz(0, 0) - 1.0).abs() < 1e-5,
            "(0,0) depth = {}, expected 1.0 (cleared)", dz(0, 0));
    assert!((dz(7, 7) - 1.0).abs() < 1e-5,
            "(7,7) depth = {}, expected 1.0 (cleared)", dz(7, 7));
}

#[test]
fn tier2_backend_depth_attachment_persists_across_passes() {
    // Two render passes back-to-back against the same depth
    // image. The cleared depth image from pass 1 should be
    // re-cleared at the start of pass 2 (Vulkan's default
    // LoadOp = Clear semantics).
    use aqueduct_gpu::frame::{
        BindDepthAttachmentCmd, BindVertexBufCmd, DrawCmd, FrameBuilder,
        SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        Tier2DepthState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_id = registry.register(&build_constant_color_spirv([0.0, 1.0, 0.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let color_id = ResourceId::new(IdNamespace::IcdRuntime, 0x41001);
    let depth_id = ResourceId::new(IdNamespace::IcdRuntime, 0x41002);
    let pipe_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x41003);
    let vbuf_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x41004);
    backend.image_created(color_id, 8, 8);
    backend.register_depth_image(depth_id, 8, 8);
    backend.bind_pipeline_vs(pipe_id, vs_id);
    backend.bind_pipeline(pipe_id, fs_id);
    backend.bind_layout(pipe_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });
    backend.bind_raster_state(pipe_id,
        Some(Tier2DepthState { test_enable: true, write_enable: true, ..Default::default() }),
        None, &[], None, Default::default(), None, false);

    let mut src = Vec::new();
    for v in [[-0.5_f32, -0.5, 0.5], [0.5, -0.5, 0.5], [0.0, 0.5, 0.5]] {
        for f in v { src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, 36);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    // Build a frame with TWO render passes: each binds the same
    // depth image with clear=1.0, draws the triangle at z=0.5.
    let mut fb = FrameBuilder::new(8192);
    for _pass in 0..2 {
        let mut begin = [0u8; 12];
        begin[..4].copy_from_slice(&color_id.raw().to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
        fb.push_bind_depth_attachment(BindDepthAttachmentCmd {
            image_id: depth_id.raw(), clear_value: 1.0,
        }).unwrap();
        fb.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: 8.0, height: 8.0,
            min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        fb.push(FrameOp::BindPipeline, &pipe_id.raw().to_le_bytes()).unwrap();
        fb.push_bind_vertex_buf(BindVertexBufCmd {
            binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
        }).unwrap();
        fb.push_draw(DrawCmd {
            vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
        }).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    }

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x41005);
    backend.submit_frame(fence, 1, fb.as_bytes());

    // Both passes drew the same triangle at z=0.5; final depth
    // image's interior is 0.5 (regardless of which pass won
    // the LESS test -- both equal-z passes from a freshly-
    // cleared depth buffer write 0.5).
    let depth = backend.read_depth_image_pixels(depth_id).unwrap();
    let dz = |x: usize, y: usize| -> f32 { depth[y * 8 + x] };
    assert!((dz(3, 3) - 0.5).abs() < 1e-5);
    assert!((dz(0, 0) - 1.0).abs() < 1e-5,
            "background still cleared after both passes; got {}", dz(0, 0));
}

#[test]
fn tier2_backend_a_pass_that_loads_its_depth_draws_on_what_the_last_one_left() {
    // A depth pre-pass: the first pass leaves the triangle's depth, the
    // second loads it and draws where the depth is equal, in green. A
    // second pass that cleared its depth instead would draw nothing.
    use aqueduct_gpu::frame::{
        BindDepthAttachmentCmd, BindVertexBufCmd, DrawCmd, FrameBuilder,
        SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        Tier2DepthState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_passthrough_vs_d5()).unwrap();
    let fs_id = registry.register(&build_constant_color_spirv([0.0, 1.0, 0.0, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let color_id = ResourceId::new(IdNamespace::IcdRuntime, 0x41101);
    let depth_id = ResourceId::new(IdNamespace::IcdRuntime, 0x41102);
    let pipe_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x41103);
    let vbuf_id  = ResourceId::new(IdNamespace::IcdRuntime, 0x41104);
    backend.image_created(color_id, 8, 8);
    backend.register_depth_image(depth_id, 8, 8);
    backend.bind_pipeline_vs(pipe_id, vs_id);
    backend.bind_pipeline(pipe_id, fs_id);
    backend.bind_layout(pipe_id, VertexInputState {
        bindings: vec![VertexBindingDesc {
            binding: 0, stride: 12, per_instance: false,
        }],
        attributes: vec![VertexAttributeDesc {
            location: 0, binding: 0,
            format: VertexFormat::R32g32b32Sfloat, offset: 0,
        }],
    });
    backend.bind_raster_state(pipe_id,
        Some(Tier2DepthState { test_enable: true, write_enable: true, compare_op: aqueduct_gpu::Tier2CompareOp::LessOrEqual, ..Default::default() }),
        None, &[], None, Default::default(), None, false);

    let mut src = Vec::new();
    for v in [[-0.5_f32, -0.5, 0.5], [0.5, -0.5, 0.5], [0.0, 0.5, 0.5]] {
        for f in v { src.extend_from_slice(&f.to_le_bytes()); }
    }
    backend.buffer_created(vbuf_id, 36);
    backend.buffer_write_bytes(vbuf_id, 0, &src).unwrap();

    // Both passes name a clear value of 1.0; the second keeps its depth.
    // What it clears its colour to is what the first drew over.
    let mut fb = FrameBuilder::new(8192);
    for loads in [false, true] {
        let mut begin = [0u8; 12];
        begin[..4].copy_from_slice(&color_id.raw().to_le_bytes());
        begin[8..].copy_from_slice(&(if loads { 0x402u32 } else { 0 }).to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
        if loads {
            fb.push(FrameOp::SetDepthCompareOp, &2u32.to_le_bytes()).unwrap();
        }
        fb.push_bind_depth_attachment(BindDepthAttachmentCmd {
            image_id: depth_id.raw(), clear_value: 1.0,
        }).unwrap();
        fb.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: 8.0, height: 8.0,
            min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        fb.push(FrameOp::BindPipeline, &pipe_id.raw().to_le_bytes()).unwrap();
        fb.push_bind_vertex_buf(BindVertexBufCmd {
            binding: 0, buffer_id: vbuf_id.raw(), offset: 0,
        }).unwrap();
        fb.push_draw(DrawCmd {
            vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
        }).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    }

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0x41105);
    backend.submit_frame(fence, 1, fb.as_bytes());

    let depth = backend.read_depth_image_pixels(depth_id).unwrap();
    assert!((depth[3 * 8 + 3] - 0.5).abs() < 1e-5, "the triangle's depth is there: {}", depth[3 * 8 + 3]);
    let colour = backend.read_image_pixels(color_id).unwrap();
    let pixel = |x: usize, y: usize| &colour[(y * 8 + x) * 4..][..4];
    assert_eq!(pixel(3, 3), [0, 255, 0, 255], "the second pass drew where the first had been");
    assert_eq!(pixel(0, 0), [0, 0, 0, 0], "and nowhere else");
}

/// A vertex shader that emits a full-screen triangle purely from
/// `gl_VertexIndex` — no vertex-input attributes, no bound vertex
/// buffer. This is the canonical post-processing / present pattern
/// (`vkCmdDraw(3, 1, 0, 0)`). Identical to the cross-tier shaded
/// test's builder: idx → clip pos covering [-1,1]² with one tri.
fn build_fullscreen_tri_vs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![v4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset,
        vec![Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32t);
    let in_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(in_idx, Decoration::BuiltIn,
        vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let c0i = b.constant_bit32(i32t, 0);
    let c1i = b.constant_bit32(i32t, 1);
    let c2i = b.constant_bit32(i32t, 2);
    let c2f = b.constant_bit32(f32t, 2.0f32.to_bits());
    let c1f = b.constant_bit32(f32t, 1.0f32.to_bits());
    let c0f = b.constant_bit32(f32t, 0.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let idx = b.load(i32t, None, in_idx, None, vec![]).unwrap();
    let sh = b.shift_left_logical(i32t, None, idx, c1i).unwrap();
    let xb = b.bitwise_and(i32t, None, sh, c2i).unwrap();
    let yb = b.bitwise_and(i32t, None, idx, c2i).unwrap();
    let xf = b.convert_s_to_f(f32t, None, xb).unwrap();
    let yf = b.convert_s_to_f(f32t, None, yb).unwrap();
    let xm = b.f_mul(f32t, None, xf, c2f).unwrap();
    let x = b.f_sub(f32t, None, xm, c1f).unwrap();
    let ym = b.f_mul(f32t, None, yf, c2f).unwrap();
    let y = b.f_sub(f32t, None, ym, c1f).unwrap();
    let pos = b.composite_construct(v4, None, vec![x, y, c0f, c1f]).unwrap();
    let dst = b.access_chain(ptr_out_v4, None, pv_var, vec![c0i]).unwrap();
    b.store(dst, pos, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_idx, pv_var]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Regression: a vertex-less draw — a full-screen-triangle VS that
/// reads only `gl_VertexIndex`, with NO vertex-input layout ever
/// bound and NO vertex buffer — must render, not be skipped.
///
/// Before the fix, `dispatch_draw` bailed with "pipeline … has no
/// vertex-input layout; skipping" (observed in the in-VM routing
/// demo), leaving the surface unrenderable on Tier-2. The fix
/// defaults an absent layout to an empty `VertexInputState`, so the
/// VS runs once per vertex with the correct `gl_VertexIndex`.
#[test]
fn tier2_backend_vertexless_fullscreen_triangle_renders() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));

    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry
        .register(&build_constant_color_spirv([0.1, 0.8, 0.3, 1.0]))
        .expect("fs");
    let backend = Tier2Backend::new(registry);

    let image_id    = ResourceId::new(IdNamespace::IcdRuntime, 0xF101);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF102);

    backend.image_created(image_id, 8, 8);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    // Deliberately NO bind_layout: this is the vertex-less case.

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0,
        min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    // No BindVertexBuf. Three vertices sourced from gl_VertexIndex.
    fb.push_draw(DrawCmd {
        vertex_count: 3, instance_count: 1,
        first_vertex: 0, first_instance: 0,
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();

    let fence = ResourceId::new(IdNamespace::IcdRuntime, 0xF104);
    backend.submit_frame(fence, 1, fb.as_bytes());

    // The draw must have executed (not skipped for "no layout").
    assert_eq!(backend.draw_count(), 1, "vertex-less draw was skipped");

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 8 + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    // FS constant [0.1, 0.8, 0.3, 1.0] → ~[26, 204, 77, 255].
    let green = [26u8, 204, 77, 255];
    // The full-screen triangle covers (-1,-1),(3,-1),(-1,3) — every
    // pixel of the 8×8 target is inside it.
    for (x, y) in [(0, 0), (4, 4), (7, 0), (0, 7), (3, 5)] {
        assert_eq!(px(x, y), green,
            "vertex-less full-screen triangle should cover ({x},{y}); \
             got {:?}", px(x, y));
    }
}

/// Vertex-less full-screen-triangle VS that also writes screen-space UV in
/// [0,1] as a `Location=0` vec4 varying. Pairs with a varying-reading FS to
/// exercise the VS→FS varying path on the compiled Tier-2 backend.
fn build_fullscreen_tri_uv_vs() -> Vec<u8> {
    build_fullscreen_tri_uv_vs_at(0)
}

/// The same with the UV at `Location=at`; past 0 it also writes a vec3 of
/// ones at `Location=0`, so that the UV is not the first varying.
fn build_fullscreen_tri_uv_vs_at(at: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![v4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32t);
    let in_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(in_idx, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let uv_var = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(uv_var, Decoration::Location, vec![Operand::LiteralBit32(at)]);
    let mut iface = vec![in_idx, pv_var, uv_var];
    let c0i = b.constant_bit32(i32t, 0);
    let c1i = b.constant_bit32(i32t, 1);
    let c2i = b.constant_bit32(i32t, 2);
    let c2f = b.constant_bit32(f32t, 2.0f32.to_bits());
    let c1f = b.constant_bit32(f32t, 1.0f32.to_bits());
    let chalf = b.constant_bit32(f32t, 0.5f32.to_bits());
    let c0f = b.constant_bit32(f32t, 0.0f32.to_bits());
    let first = (at > 0).then(|| {
        let v3 = b.type_vector(f32t, 3);
        let ptr = b.type_pointer(None, StorageClass::Output, v3);
        let var = b.variable(ptr, None, StorageClass::Output, None);
        b.decorate(var, Decoration::Location, vec![Operand::LiteralBit32(0)]);
        iface.push(var);
        (var, b.constant_composite(v3, vec![c1f, c1f, c1f]))
    });
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let idx = b.load(i32t, None, in_idx, None, vec![]).unwrap();
    let sh = b.shift_left_logical(i32t, None, idx, c1i).unwrap();
    let xb = b.bitwise_and(i32t, None, sh, c2i).unwrap();
    let yb = b.bitwise_and(i32t, None, idx, c2i).unwrap();
    let xf = b.convert_s_to_f(f32t, None, xb).unwrap();
    let yf = b.convert_s_to_f(f32t, None, yb).unwrap();
    let xm = b.f_mul(f32t, None, xf, c2f).unwrap();
    let x = b.f_sub(f32t, None, xm, c1f).unwrap();
    let ym = b.f_mul(f32t, None, yf, c2f).unwrap();
    let y = b.f_sub(f32t, None, ym, c1f).unwrap();
    let pos = b.composite_construct(v4, None, vec![x, y, c0f, c1f]).unwrap();
    let dst = b.access_chain(ptr_out_v4, None, pv_var, vec![c0i]).unwrap();
    b.store(dst, pos, None, vec![]).unwrap();
    let ux = b.f_mul(f32t, None, x, chalf).unwrap();
    let u = b.f_add(f32t, None, ux, chalf).unwrap();
    let vy = b.f_mul(f32t, None, y, chalf).unwrap();
    let v = b.f_add(f32t, None, vy, chalf).unwrap();
    let uv = b.composite_construct(v4, None, vec![u, v, c0f, c1f]).unwrap();
    b.store(uv_var, uv, None, vec![]).unwrap();
    if let Some((var, ones)) = first {
        b.store(var, ones, None, vec![]).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", iface);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// FS that passes a `Location=0` vec4 input varying straight to the output.
fn build_uv_passthrough_fs() -> Vec<u8> {
    build_uv_passthrough_fs_at(0)
}

/// The same reading `Location=at`, its only input.
fn build_uv_passthrough_fs_at(at: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in = b.type_pointer(None, StorageClass::Input, v4);
    let in_uv = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(in_uv, Decoration::Location, vec![Operand::LiteralBit32(at)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let uv = b.load(v4, None, in_uv, None, vec![]).unwrap();
    b.store(out, uv, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![in_uv, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn tier2_backend_vs_output_varying_roundtrip() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    const N: u32 = 32;
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_fullscreen_tri_uv_vs()).expect("vs");
    let fs_id = registry.register(&build_uv_passthrough_fs()).expect("fs");
    // The VS writes one vec4 varying (16 bytes), derived from the compiled
    // VS itself (authoritative — no client-supplied count).
    assert_eq!(registry.vs_varying_bytes(vs_id), Some(16),
        "compiled VS should report 16 varying bytes (one vec4)");
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF251);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF252);
    backend.image_created(image_id, N, N);
    // bind_pipeline_vs derives + sets the varying stride; no manual call.
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd { x: 0.0, y: 0.0, width: N as f32, height: N as f32, min_depth: 0.0, max_depth: 1.0 }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF254), 1, fb.as_bytes());
    let pixels = backend.read_image_pixels(image_id).unwrap();
    let at = |x: usize, y: usize| { let i = (y * N as usize + x) * 4; [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]] };
    let (tl, br) = (at(1, 1), at(30, 30));
    eprintln!("vs-varying TL={tl:?} BR={br:?}");
    // Interpolated screen UV: TL dark, BR bright (R≈u, G≈v).
    assert!(br[0] > 180 && br[1] > 180, "BR bright, got {br:?}");
    assert!(tl[0] < 60 && tl[1] < 60, "TL dark, got {tl:?}");
}

/// Varyings meet by location, not by where each shader packs them: a
/// fragment shader that reads only the second of its vertex shader's
/// varyings gets that one, and one that reads a location nobody writes
/// gets zeros.
#[test]
fn tier2_backend_a_fragment_shader_may_leave_out_a_varying_before_the_one_it_reads() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    const N: u32 = 16;
    let (_cache, registry) = tier2_registry();
    let picture = |written: u32, read: u32| -> Vec<u8> {
        let vs = registry.register(&build_fullscreen_tri_uv_vs_at(written)).expect("vs");
        let fs = registry.register(&build_uv_passthrough_fs_at(read)).expect("fs");
        let backend = Tier2Backend::new(registry.clone());
        let image = ResourceId::new(IdNamespace::IcdRuntime, 0xF261);
        let pipeline = ResourceId::new(IdNamespace::IcdRuntime, 0xF262);
        backend.image_created(image, N, N);
        backend.bind_pipeline_vs(pipeline, vs);
        backend.bind_pipeline(pipeline, fs);
        let mut fb = FrameBuilder::new(4096);
        let mut begin = [0u8; 12];
        begin[..4].copy_from_slice(&image.raw().to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
        fb.push(FrameOp::BindPipeline, &pipeline.raw().to_le_bytes()).unwrap();
        fb.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: N as f32, height: N as f32, min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        fb.push_draw(DrawCmd {
            vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0,
        }).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF263), 1, fb.as_bytes());
        backend.read_image_pixels(image).unwrap()
    };
    let gradient = picture(0, 0);
    assert!(gradient[..4] != gradient[gradient.len() - 4..], "the UV changes over the picture");
    assert_eq!(picture(2, 2), gradient, "the second varying alone, by its location");
    assert_eq!(picture(2, 5), vec![0; gradient.len()], "a location nobody writes");
}

/// `gl_FragCoord` fragment shader: a gradient `(x/W, y/H, 0.5, 1)` read from
/// the FragCoord builtin (no vertex buffer, no varyings). Used to verify the
/// Tier-2 FragCoord fix (frontend routes the FragCoord-decorated load to
/// `Op::LoadBuiltin(FragCoord)`; the backend materialises it from the
/// per-pixel frag_coord params).
fn build_fragcoord_gradient_fs(w: u32, h: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
        ExecutionModel, FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let fragcoord = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(fragcoord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let inv_w = b.constant_bit32(f32t, (1.0f32 / w as f32).to_bits());
    let inv_h = b.constant_bit32(f32t, (1.0f32 / h as f32).to_bits());
    let chalf = b.constant_bit32(f32t, 0.5f32.to_bits());
    let cone = b.constant_bit32(f32t, 1.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let fc = b.load(v4, None, fragcoord, None, vec![]).unwrap();
    let fx = b.composite_extract(f32t, None, fc, vec![0]).unwrap();
    let fy = b.composite_extract(f32t, None, fc, vec![1]).unwrap();
    let u = b.f_mul(f32t, None, fx, inv_w).unwrap();
    let v = b.f_mul(f32t, None, fy, inv_h).unwrap();
    let color = b.composite_construct(v4, None, vec![u, v, chalf, cone]).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![fragcoord, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// gl_FragCoord + GLSL.std.450: an orange diamond on a blue/green gradient,
/// the original scanout-demo shape. Exercises FragCoord *and* FAbs/FClamp/FMix
/// together (no vertex buffer, no varyings).
fn build_fragcoord_diamond_fs(w: u32, h: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
        ExecutionModel, FunctionControl, MemoryModel, StorageClass,
    };
    const FABS: u32 = 4;
    const FCLAMP: u32 = 43;
    const FMIX: u32 = 46;
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    let glsl = b.ext_inst_import("GLSL.std.450");
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v3 = b.type_vector(f32t, 3);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let fragcoord = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(fragcoord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let k = |b: &mut rspirv::dr::Builder, x: f32| b.constant_bit32(f32t, x.to_bits());
    let inv_w = k(&mut b, 1.0 / w as f32);
    let inv_h = k(&mut b, 1.0 / h as f32);
    let half = k(&mut b, 0.5);
    let edge = k(&mut b, 0.30);
    let sharp = k(&mut b, 12.0);
    let zero = k(&mut b, 0.0);
    let one = k(&mut b, 1.0);
    let bg_rx = k(&mut b, 0.35);
    let bg_gy = k(&mut b, 0.55);
    let bg_b = k(&mut b, 0.75);
    let fg_r = k(&mut b, 1.0);
    let fg_g = k(&mut b, 0.55);
    let fg_b = k(&mut b, 0.10);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let fc = b.load(v4, None, fragcoord, None, vec![]).unwrap();
    let fx = b.composite_extract(f32t, None, fc, vec![0]).unwrap();
    let fy = b.composite_extract(f32t, None, fc, vec![1]).unwrap();
    let u = b.f_mul(f32t, None, fx, inv_w).unwrap();
    let v = b.f_mul(f32t, None, fy, inv_h).unwrap();
    let du = b.f_sub(f32t, None, u, half).unwrap();
    let dv = b.f_sub(f32t, None, v, half).unwrap();
    let adx = b.ext_inst(f32t, None, glsl, FABS, vec![Operand::IdRef(du)]).unwrap();
    let ady = b.ext_inst(f32t, None, glsl, FABS, vec![Operand::IdRef(dv)]).unwrap();
    let diamond = b.f_add(f32t, None, adx, ady).unwrap();
    let em = b.f_sub(f32t, None, edge, diamond).unwrap();
    let scaled = b.f_mul(f32t, None, em, sharp).unwrap();
    let t = b.ext_inst(f32t, None, glsl, FCLAMP,
        vec![Operand::IdRef(scaled), Operand::IdRef(zero), Operand::IdRef(one)]).unwrap();
    let br = b.f_mul(f32t, None, u, bg_rx).unwrap();
    let bgc = b.f_mul(f32t, None, v, bg_gy).unwrap();
    let bg = b.composite_construct(v3, None, vec![br, bgc, bg_b]).unwrap();
    let fg = b.composite_construct(v3, None, vec![fg_r, fg_g, fg_b]).unwrap();
    let tv = b.composite_construct(v3, None, vec![t, t, t]).unwrap();
    let rgb = b.ext_inst(v3, None, glsl, FMIX,
        vec![Operand::IdRef(bg), Operand::IdRef(fg), Operand::IdRef(tv)]).unwrap();
    let rr = b.composite_extract(f32t, None, rgb, vec![0]).unwrap();
    let gg = b.composite_extract(f32t, None, rgb, vec![1]).unwrap();
    let bb = b.composite_extract(f32t, None, rgb, vec![2]).unwrap();
    let color = b.composite_construct(v4, None, vec![rr, gg, bb, one]).unwrap();
    b.store(out, color, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![fragcoord, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Render the FragCoord diamond through both the per-pixel and the SoA span
/// path; both must agree (orange centre, blue corner).
fn render_fragcoord_diamond(span: bool) -> [[u8; 4]; 2] {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    const N: u32 = 32;
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(&build_fragcoord_diamond_fs(N, N)).expect("diamond fs");
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF241);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF242);
    backend.image_created(image_id, N, N);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd { x: 0.0, y: 0.0, width: N as f32, height: N as f32, min_depth: 0.0, max_depth: 1.0 }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    let _ = span; // path is chosen by the ATRIUM_TIER2_SPAN env set by the caller
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF244), 1, fb.as_bytes());
    let pixels = backend.read_image_pixels(image_id).unwrap();
    let at = |x: usize, y: usize| { let i = (y * N as usize + x) * 4; [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]] };
    [at(16, 16), at(1, 1)]
}

#[test]
fn tier2_backend_gl_fragcoord_diamond() {
    let [centre, corner] = render_fragcoord_diamond(false);
    eprintln!("diamond centre={centre:?} corner={corner:?}");
    // Centre inside the diamond → orange (R high, G mid, B low).
    assert!(centre[0] > 200 && centre[1] > 110 && centre[1] < 180 && centre[2] < 70,
        "centre should be the orange diamond, got {centre:?}");
    // Corner outside → blue gradient background (B high, R low).
    assert!(corner[2] > 150 && corner[0] < 80,
        "corner should be the blue gradient, got {corner:?}");
}

#[test]
fn tier2_registry_fs_pixel_invariant_classification() {
    // The const-fill fast path's gate: a const-colour FS is pixel-invariant
    // (call once, reuse); a FragCoord or varying-reading FS is not.
    let cache_dir = TempDir::new().unwrap();
    let registry = Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    });
    let const_fs = registry.register(&build_constant_color_spirv([0.9, 0.9, 0.9, 0.85])).unwrap();
    let fragcoord_fs = registry.register(&build_fragcoord_gradient_fs(32, 32)).unwrap();
    let varying_fs = registry.register(&build_uv_passthrough_fs()).unwrap();
    assert!(registry.fs_pixel_invariant(const_fs), "const-colour FS is pixel-invariant");
    assert!(!registry.fs_pixel_invariant(fragcoord_fs), "FragCoord FS is NOT invariant");
    assert!(!registry.fs_pixel_invariant(varying_fs), "varying-reading FS is NOT invariant");
}

#[test]
fn tier2_backend_gl_fragcoord_gradient() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    const N: u32 = 32;
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(&build_fragcoord_gradient_fs(N, N)).expect("fragcoord fs");
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF231);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF232);
    backend.image_created(image_id, N, N);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd { x: 0.0, y: 0.0, width: N as f32, height: N as f32, min_depth: 0.0, max_depth: 1.0 }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF234), 1, fb.as_bytes());
    let pixels = backend.read_image_pixels(image_id).unwrap();
    let at = |x: usize, y: usize| { let i = (y * N as usize + x) * 4; [pixels[i], pixels[i+1], pixels[i+2], pixels[i+3]] };
    // gl_FragCoord.xy in pixels → u=x/N, v=y/N. R grows with x, G with y.
    let tl = at(1, 1);
    let br = at(30, 30);
    eprintln!("fragcoord gradient TL={tl:?} BR={br:?}");
    assert!(br[0] > 180 && br[1] > 180, "bottom-right bright (u,v→1), got {br:?}");
    assert!(tl[0] < 60 && tl[1] < 60, "top-left dark (u,v→0), got {tl:?}");
    // Red tracks x, green tracks y: a horizontal-only sample is red-dominant.
    let right_mid = at(30, 2);
    assert!(right_mid[0] > 180 && right_mid[1] < 60,
        "right-but-top is red-dominant (high u, low v), got {right_mid:?}");
}

#[test]
fn tier2_backend_scanout_nested_squares_via_scissor() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    const N: u32 = 32;
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    // Proven primitives only: the vertex-less full-screen triangle + a
    // constant-colour FS (the green-triangle path), one pipeline per colour,
    // each draw clipped to a scissor rect → nested coloured squares. No
    // varyings / FragCoord / ext-inst (all of which crash the compiled Tier-2
    // path here — see scratch notes). This is what the scanout demo draws.
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let blue = registry.register(&build_constant_color_spirv([0.10, 0.20, 0.90, 1.0])).unwrap();
    let orange = registry.register(&build_constant_color_spirv([1.0, 0.55, 0.10, 1.0])).unwrap();
    let white = registry.register(&build_constant_color_spirv([0.95, 0.95, 0.95, 1.0])).unwrap();
    let backend = Tier2Backend::new(registry);

    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF201);
    backend.image_created(image_id, N, N);
    // One pipeline per colour (shared VS).
    let squares = [
        (ResourceId::new(IdNamespace::IcdRuntime, 0xF210), blue,   (4u32, 4u32, 24u32, 24u32)),
        (ResourceId::new(IdNamespace::IcdRuntime, 0xF211), orange, (10, 10, 12, 12)),
        (ResourceId::new(IdNamespace::IcdRuntime, 0xF212), white,  (14, 14, 4, 4)),
    ];
    for (pid, fs, _) in &squares {
        backend.bind_pipeline_vs(*pid, vs_id);
        backend.bind_pipeline(*pid, *fs);
    }

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    // Clear to dark.
    begin[4..8].copy_from_slice(&[10u8, 10, 10, 255]);
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: N as f32, height: N as f32, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    for (pid, _, (x, y, w, h)) in &squares {
        fb.push(FrameOp::BindPipeline, &pid.raw().to_le_bytes()).unwrap();
        fb.push(FrameOp::SetScissor,
            &aqueduct_gpu::frame::SetScissorCmd { x: *x, y: *y, width: *w, height: *h }.to_bytes()).unwrap();
        fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    }
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF204), 1, fb.as_bytes());

    let pixels = backend.read_image_pixels(image_id).unwrap();
    let px = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * N as usize + x) * 4;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    // Centre = innermost white square.
    let c = px(16, 16);
    assert!(c[0] > 200 && c[1] > 200 && c[2] > 200, "centre should be white, got {c:?}");
    // Inside the orange ring (between mid and inner squares).
    let o = px(11, 11);
    assert!(o[0] > 200 && o[1] > 110 && o[1] < 180 && o[2] < 70,
        "should be orange, got {o:?}");
    // Inside the blue ring.
    let bl = px(6, 6);
    assert!(bl[2] > 200 && bl[0] < 90, "should be blue, got {bl:?}");
    // Corner outside all squares = the dark clear.
    let bg = px(1, 1);
    assert!(bg[0] < 40 && bg[1] < 40 && bg[2] < 40, "corner should be dark clear, got {bg:?}");
}

/// Wire sizes are capped: a hostile client can't make the host
/// allocate without bound (docs/spec/tier2-robust-access.md §4).
#[test]
fn tier2_backend_refuses_oversized_images() {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    let backend = Tier2Backend::new(registry);
    let id = |n| ResourceId::new(IdNamespace::IcdRuntime, n);
    // 16K x 16K x 4 billion layers would be ~4 EiB.
    backend.image_created_layered(id(0x3000), 16384, 16384, u32::MAX);
    assert!(backend.read_image_pixels(id(0x3000)).is_none());
    // Within each per-axis cap but over the per-image byte cap.
    backend.image_created_layered(id(0x3001), 16384, 16384, 8);
    assert!(backend.read_image_pixels(id(0x3001)).is_none());
    backend.image_created_layered(id(0x3002), 64, 64, 4);
    assert!(backend.read_image_pixels(id(0x3002)).is_some());
}

/// A path op whose command count says 4 billion but whose body holds
/// none fails to decode instead of reserving ~100 GiB.
#[test]
fn tier1_path_with_huge_command_count_is_rejected() {
    use aqueduct_gpu_host::software::PathOpParams;
    let mut b = vec![0u8; PathOpParams::HEADER_LEN];
    b[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(PathOpParams::from_bytes(&b).is_err());
}

/// A fragment shader writing a constant `vec4` to location 0 and a
/// constant `uvec2` to location 1, as a renderer with a colour target and
/// a visibility (ids) target does.
fn build_colour_and_ids_fs(rgba: [f32; 4], ids: [u32; 2]) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let u32t = b.type_int(32, 0);
    let v4 = b.type_vector(f32t, 4);
    let uv2 = b.type_vector(u32t, 2);
    let void_fn = b.type_function(void, vec![]);
    let ptr_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_uv2 = b.type_pointer(None, StorageClass::Output, uv2);
    let cs: Vec<_> = rgba.iter().map(|x| b.constant_bit32(f32t, x.to_bits())).collect();
    let colour = b.constant_composite(v4, cs);
    let is: Vec<_> = ids.iter().map(|x| b.constant_bit32(u32t, *x)).collect();
    let idv = b.constant_composite(uv2, is);
    let out0 = b.variable(ptr_v4, None, StorageClass::Output, None);
    b.decorate(out0, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let out1 = b.variable(ptr_uv2, None, StorageClass::Output, None);
    b.decorate(out1, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    b.store(out0, colour, None, vec![]).unwrap();
    b.store(out1, idv, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![out0, out1]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// `out = frame.tint * dFdx(gl_FragCoord.x)`, with `frame` a uniform block
/// at set 0 binding 0. dFdx of the window x is 1 everywhere, so the output
/// is the block's colour; the derivative puts the fragment shader's
/// uniforms argument in descriptor-table mode.
fn build_ubo_times_derivative_fs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode,
        ExecutionModel, FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let block = b.type_struct(vec![v4]);
    b.decorate(block, Decoration::Block, vec![]);
    b.member_decorate(block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_block = b.type_pointer(None, StorageClass::Uniform, block);
    let ptr_u_v4 = b.type_pointer(None, StorageClass::Uniform, v4);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let frame = b.variable(ptr_block, None, StorageClass::Uniform, None);
    b.decorate(frame, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(frame, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let coord = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(coord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let out = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c0 = b.constant_bit32(i32t, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p = b.access_chain(ptr_u_v4, None, frame, vec![c0]).unwrap();
    let tint = b.load(v4, None, p, None, vec![]).unwrap();
    let fc = b.load(v4, None, coord, None, vec![]).unwrap();
    let x = b.composite_extract(f32t, None, fc, vec![0]).unwrap();
    let dx = b.d_pdx(f32t, None, x).unwrap();
    let v = b.vector_times_scalar(v4, None, tint, dx).unwrap();
    b.store(out, v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![frame, coord, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn tier2_registry() -> (TempDir, Arc<Tier2Registry>) {
    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: locate_compile_binary(),
    }));
    (cache_dir, registry)
}

fn texel_words(pixels: &[u8], bpt: usize, w: usize, x: usize, y: usize) -> Vec<u32> {
    let i = (y * w + x) * bpt;
    pixels[i..i + bpt].chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// A pass with an RGBA32F colour target and an RG32UI ids target keeps
/// both at full width: floats exact, ids bit for bit, the second target
/// first cleared by `vkCmdClearAttachments` with raw integer words.
#[test]
fn tier2_backend_wide_colour_and_id_targets_keep_every_bit() {
    use aqueduct_gpu::frame::{
        ClearAttachment, ClearAttachmentsCmd, ClearRect, DrawCmd, FrameBuilder,
        SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let colour = [0.1f32, 0.8, 0.3, 1.0];
    let ids = [0xDEAD_BEEF_u32, 7];
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(&build_colour_and_ids_fs(colour, ids)).expect("fs");
    let backend = Tier2Backend::new(registry);

    let colour_img = ResourceId::new(IdNamespace::IcdRuntime, 0xF301);
    let ids_img = ResourceId::new(IdNamespace::IcdRuntime, 0xF302);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF303);
    backend.image_created(colour_img, 8, 8);
    backend.set_image_format(colour_img, 109); // R32G32B32A32_SFLOAT
    backend.image_created(ids_img, 8, 8);
    backend.set_image_format(ids_img, 101); // R32G32_UINT
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);

    // Pass 1: clear the ids target to (5, 9) and draw nothing.
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&colour_img.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    let mut mrt = Vec::new();
    mrt.extend_from_slice(&1u32.to_le_bytes());
    mrt.extend_from_slice(&ids_img.raw().to_le_bytes());
    fb.push(FrameOp::BindColorAttachments, &mrt).unwrap();
    let mut cv = [0u8; 16];
    cv[..4].copy_from_slice(&5u32.to_le_bytes());
    cv[4..8].copy_from_slice(&9u32.to_le_bytes());
    fb.push_clear_attachments(&ClearAttachmentsCmd {
        attachments: vec![ClearAttachment { aspect_mask: 1, color_attachment: 1, clear_value: cv }],
        rects: vec![ClearRect { x: 0, y: 0, width: 8, height: 8, base_array_layer: 0, layer_count: 1 }],
    }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF304), 1, fb.as_bytes());

    let id_px = backend.read_image_pixels(ids_img).unwrap();
    assert_eq!(id_px.len(), 8 * 8 * 8, "RG32UI target is 8 bytes a texel");
    assert_eq!(texel_words(&id_px, 8, 8, 3, 4), vec![5, 9], "cleared ids");

    // Pass 2: one full-screen draw into both targets.
    let mut fb = FrameBuilder::new(4096);
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindColorAttachments, &mrt).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF305), 2, fb.as_bytes());

    let c_px = backend.read_image_pixels(colour_img).unwrap();
    assert_eq!(c_px.len(), 8 * 8 * 16, "RGBA32F target is 16 bytes a texel");
    let id_px = backend.read_image_pixels(ids_img).unwrap();
    let want_c: Vec<u32> = colour.iter().map(|f| f.to_bits()).collect();
    for (x, y) in [(0, 0), (4, 4), (7, 7), (2, 6)] {
        assert_eq!(texel_words(&c_px, 16, 8, x, y), want_c, "colour at ({x},{y})");
        assert_eq!(texel_words(&id_px, 8, 8, x, y), ids.to_vec(), "ids at ({x},{y})");
    }
}

/// A fragment shader that reads a uniform block and also takes a
/// derivative (so its uniforms argument is the descriptor table) sees the
/// block's bytes, not the table's helper pointers. The client never says
/// the shader takes derivatives: the daemon reads that from the SPIR-V,
/// since the shader calls through the table.
#[test]
fn tier2_backend_fragment_uniform_block_beside_the_descriptor_table() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(&build_ubo_times_derivative_fs()).expect("fs");
    let backend = Tier2Backend::new(registry);

    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF311);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF312);
    let ubo_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF313);
    backend.image_created(image_id, 8, 8);
    backend.set_image_format(image_id, 109);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let tint = [0.25f32, 0.5, 0.75, 1.0];
    backend.buffer_created(ubo_id, 16);
    let bytes: Vec<u8> = tint.iter().flat_map(|f| f.to_le_bytes()).collect();
    backend.buffer_write_bytes(ubo_id, 0, &bytes).unwrap();

    // BindDescriptors: set 0, one write {binding 0, UNIFORM_BUFFER (6),
    // buffer, image 0, sampler 0, offset 0, range 16}.
    let mut desc = Vec::new();
    for w in [0u32, 1, 0, 6, ubo_id.raw(), 0, 0] {
        desc.extend_from_slice(&w.to_le_bytes());
    }
    desc.extend_from_slice(&0u64.to_le_bytes());
    desc.extend_from_slice(&16u64.to_le_bytes());

    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::BindDescriptors, &desc).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF314), 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    let px = backend.read_image_pixels(image_id).unwrap();
    let want: Vec<u32> = tint.iter().map(|f| f.to_bits()).collect();
    for (x, y) in [(0, 0), (5, 3), (7, 7)] {
        assert_eq!(texel_words(&px, 16, 8, x, y), want, "colour at ({x},{y})");
    }
}

/// A shader whose Tier-2 compile fails (here: no compiler binary, as when a
/// jail forbids starting it) must fail pipeline creation on the Tier-2
/// backend, not create a pipeline that draws nothing.
#[test]
fn session_refuses_a_pipeline_whose_tier2_compile_failed() {
    use std::thread;

    use aqueduct::Connection;
    use aqueduct_gpu::ClientKind;
    use aqueduct_gpu::backends::{BackendId, GpuVendor};
    use aqueduct_gpu::payloads::{PipelineKind, ShaderKind};
    use aqueduct_gpu_client::GpuClient;
    use aqueduct_gpu_host::{Backend, Listener};

    let cache_dir = TempDir::new().unwrap();
    let registry = Arc::new(Tier2Registry::new(LoaderConfig {
        cache_root: cache_dir.path().to_path_buf(),
        abi_version: atrium_spv_ir::TIER2_SHADER_ABI_VERSION,
        compile_binary: cache_dir.path().join("no-such-atrium-spv-compile"),
    }));
    let backend = Arc::new(Tier2Backend::new(registry.clone()));
    let backend_dyn: Arc<dyn Backend> = backend.clone();
    let sock_dir = TempDir::new().unwrap();
    let sock = sock_dir.path().join("tier2-refuse.sock");
    let listener = Listener::bind(&sock, backend_dyn)
        .unwrap()
        .with_tier2_registry(registry.clone());
    let _server = thread::spawn(move || { let _ = listener.accept_loop(); });

    let spirv = build_constant_color_spirv([0.2, 0.3, 0.4, 1.0]);
    let mut hash = [0u8; 32];
    {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(&spirv);
        hash.copy_from_slice(&h.finalize());
    }
    let conn = Connection::connect(&sock).unwrap();
    let mut client = GpuClient::new(conn);
    client.handshake(ClientKind::FrescodRenderer).unwrap();
    let shader_id = client
        .upload_shader(hash, ShaderKind::SpirV, BackendId::new(GpuVendor::Software, 2), spirv)
        .expect("the upload itself is still accepted");
    // Unchecked: the create itself is fire-and-forget; the next fence wait
    // carries the refusal (the ICD turns it into VK_ERROR_DEVICE_LOST).
    client
        .create_pipeline(PipelineKind::Graphics, vec![shader_id, shader_id], vec![])
        .unwrap();
    let fence = aqueduct_gpu::ids::ResourceId::new(aqueduct_gpu::ids::IdNamespace::IcdRuntime, 0xB001);
    let err = client
        .wait_fence(fence, 1_000_000)
        .expect_err("a pipeline with an uncompiled Tier-2 shader must be refused");
    let msg = format!("{err:?}");
    assert!(msg.contains("did not compile for the CPU executor"), "{msg}");
}

/// One constant fragment output: float or uint lanes (1 to 4).
#[derive(Clone)]
enum ConstOut {
    F(Vec<f32>),
    U(Vec<u32>),
}

/// A fragment shader storing each `(location, value)` constant to its
/// Location-decorated output, in the order given.
fn build_const_outputs_fs(outs: &[(u32, ConstOut)]) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let u32t = b.type_int(32, 0);
    let void_fn = b.type_function(void, vec![]);
    let mut vars = Vec::new();
    let mut stores = Vec::new();
    for (loc, out) in outs {
        let (scalar, words): (_, Vec<u32>) = match out {
            ConstOut::F(v) => (f32t, v.iter().map(|f| f.to_bits()).collect()),
            ConstOut::U(v) => (u32t, v.clone()),
        };
        let ty = if words.len() == 1 { scalar } else { b.type_vector(scalar, words.len() as u32) };
        let lanes: Vec<_> = words.iter().map(|w| b.constant_bit32(scalar, *w)).collect();
        let value = if words.len() == 1 { lanes[0] } else { b.constant_composite(ty, lanes) };
        let ptr = b.type_pointer(None, StorageClass::Output, ty);
        let var = b.variable(ptr, None, StorageClass::Output, None);
        b.decorate(var, Decoration::Location, vec![Operand::LiteralBit32(*loc)]);
        vars.push(var);
        stores.push((var, value));
    }
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    for (var, value) in stores {
        b.store(var, value, None, vec![]).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vars);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// The sRGB transfer function, as a byte.
fn srgb_byte(linear: f32) -> u8 {
    let c = linear.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
    (s * 255.0).round() as u8
}

fn assert_near_bytes(got: &[u8], want: [u8; 4], what: &str) {
    for i in 0..4 {
        assert!(got[i].abs_diff(want[i]) <= 1, "{what}: got {got:?}, want {want:?}");
    }
}

/// Draw one full-screen triangle into `targets` (slot 0 first, each a
/// 4×4 image of the given `VkFormat`) with `fs`, after a clear of every
/// target to the raw words `clear`. Returns each target's pixels.
fn draw_into_targets(
    fs: &[u8],
    targets: &[u32],
    clear: [u32; 4],
    blend: Option<aqueduct_gpu::Tier2BlendState>,
) -> Vec<Vec<u8>> {
    use aqueduct_gpu::frame::{
        ClearAttachment, ClearAttachmentsCmd, ClearRect, DrawCmd, FrameBuilder,
        SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(fs).expect("fs");
    let backend = Tier2Backend::new(registry);
    let ids: Vec<ResourceId> = (0..targets.len())
        .map(|i| ResourceId::new(IdNamespace::IcdRuntime, 0xF401 + i as u32)).collect();
    for (id, fmt) in ids.iter().zip(targets) {
        backend.image_created(*id, 4, 4);
        backend.set_image_format(*id, *fmt);
    }
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF420);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    if let Some(bs) = blend {
        backend.bind_pipeline_raster_state(pipeline_id, None, Some(bs), &[], None,
            Default::default(), None, false);
    }

    let mut fb = FrameBuilder::new(8192);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&ids[0].raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    if ids.len() > 1 {
        let mut mrt = Vec::new();
        mrt.extend_from_slice(&((ids.len() - 1) as u32).to_le_bytes());
        for id in &ids[1..] {
            mrt.extend_from_slice(&id.raw().to_le_bytes());
        }
        fb.push(FrameOp::BindColorAttachments, &mrt).unwrap();
    }
    let mut cv = [0u8; 16];
    for (i, w) in clear.iter().enumerate() {
        cv[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    fb.push_clear_attachments(&ClearAttachmentsCmd {
        attachments: (0..ids.len() as u32)
            .map(|k| ClearAttachment { aspect_mask: 1, color_attachment: k, clear_value: cv })
            .collect(),
        rects: vec![ClearRect { x: 0, y: 0, width: 4, height: 4, base_array_layer: 0, layer_count: 1 }],
    }).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 4.0, height: 4.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF421), 1, fb.as_bytes());
    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    ids.iter().map(|id| backend.read_image_pixels(*id).unwrap()).collect()
}

const R8G8B8A8_UNORM: u32 = 37;
const R8G8B8A8_SRGB: u32 = 43;
const B8G8R8A8_SRGB: u32 = 50;
const R32_SFLOAT: u32 = 100;
const R32G32_UINT: u32 = 101;
const R32G32B32A32_SFLOAT: u32 = 109;

/// A linear shader output stored to an sRGB target is encoded, as the
/// only target and as the third of three; a BGRA sRGB third target is
/// encoded and swizzled.
#[test]
fn tier2_backend_srgb_targets_are_encoded_in_any_slot() {
    let lin = [0.5f32, 0.25, 0.0, 1.0];
    let want = [srgb_byte(0.5), srgb_byte(0.25), 0, 255];

    let fs = build_const_outputs_fs(&[(0, ConstOut::F(lin.to_vec()))]);
    let px = draw_into_targets(&fs, &[R8G8B8A8_SRGB], [0; 4], None);
    assert_near_bytes(&px[0][20..24], want, "sole sRGB target");

    let fs = build_const_outputs_fs(&[
        (0, ConstOut::F(vec![0.1, 0.8, 0.3, 1.0])),
        (1, ConstOut::U(vec![7, 9])),
        (2, ConstOut::F(lin.to_vec())),
    ]);
    let px = draw_into_targets(&fs, &[R32G32B32A32_SFLOAT, R32G32_UINT, R8G8B8A8_SRGB], [0; 4], None);
    assert_near_bytes(&px[2][20..24], want, "third target, RGBA sRGB");
    let px = draw_into_targets(&fs, &[R32G32B32A32_SFLOAT, R32G32_UINT, B8G8R8A8_SRGB], [0; 4], None);
    assert_near_bytes(&px[2][20..24], [want[2], want[1], want[0], want[3]], "third target, BGRA sRGB");
}

/// Blending into an sRGB target decodes the destination, blends in
/// linear, and encodes; the clear is encoded from its linear value too.
#[test]
fn tier2_backend_blending_into_srgb_is_done_in_linear() {
    use aqueduct_gpu::{Tier2BlendFactor as F, Tier2BlendState};
    let blend = Tier2BlendState {
        enable: true,
        color_src: F::SrcAlpha, color_dst: F::OneMinusSrcAlpha,
        alpha_src: F::One, alpha_dst: F::Zero,
        ..Default::default()
    };
    let clear = [0.5f32, 0.5, 0.5, 1.0].map(f32::to_bits);
    let fs = build_const_outputs_fs(&[(0, ConstOut::F(vec![1.0, 0.0, 0.0, 0.5]))]);
    // Linear: 0.5·src + 0.5·dst, dst 0.5 → R 0.75, G and B 0.25, A 0.5.
    let want = [srgb_byte(0.75), srgb_byte(0.25), srgb_byte(0.25), 128];
    for (fmts, slot) in [
        (vec![R8G8B8A8_SRGB], 0usize),
        (vec![R32G32B32A32_SFLOAT, R8G8B8A8_SRGB], 1),
    ] {
        let fs = if slot == 0 { fs.clone() } else {
            build_const_outputs_fs(&[
                (0, ConstOut::F(vec![0.0; 4])),
                (1, ConstOut::F(vec![1.0, 0.0, 0.0, 0.5])),
            ])
        };
        let px = draw_into_targets(&fs, &fmts, clear, Some(blend));
        assert_near_bytes(&px[slot][20..24], want, &format!("blend into sRGB slot {slot}"));
    }
    // The clear alone: linear 0.5 stored as its sRGB byte.
    let none = build_const_outputs_fs(&[(1, ConstOut::F(vec![0.0; 4]))]);
    let px = draw_into_targets(&none, &[R8G8B8A8_SRGB, R8G8B8A8_UNORM], clear, None);
    let half = srgb_byte(0.5);
    assert_near_bytes(&px[0][0..4], [half, half, half, 255], "sRGB clear");
    assert_near_bytes(&px[1][0..4], [0, 0, 0, 0], "second target written by location 1");
}

/// Each output lands in the target its Location names, whatever the
/// sizes before it, gaps between locations or the order of the stores.
#[test]
fn tier2_backend_outputs_land_by_location_not_by_packing() {
    let fs = build_const_outputs_fs(&[
        (3, ConstOut::F(vec![0.25, 0.5, 0.75, 1.0])),
        (0, ConstOut::F(vec![0.125])),
        (2, ConstOut::U(vec![11, 22])),
    ]);
    // Slot 1 has no output: it keeps its clear.
    let px = draw_into_targets(&fs,
        &[R32_SFLOAT, R32G32_UINT, R32G32_UINT, R32G32B32A32_SFLOAT],
        [5, 6, 0, 0], None);
    let w = |p: &[u8], i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    assert_eq!(f32::from_bits(w(&px[0], 20)), 0.125, "location 0, one float");
    assert_eq!((w(&px[1], 40), w(&px[1], 44)), (5, 6), "location 1 unwritten keeps its clear");
    assert_eq!((w(&px[2], 40), w(&px[2], 44)), (11, 22), "location 2 after a gap");
    let c: Vec<f32> = (0..4).map(|k| f32::from_bits(w(&px[3], 80 + 4 * k))).collect();
    assert_eq!(c, vec![0.25, 0.5, 0.75, 1.0], "location 3 after a one-float output");

    let fs = build_const_outputs_fs(&[
        (0, ConstOut::U(vec![3])),
        (1, ConstOut::F(vec![0.5, 0.25])),
        (2, ConstOut::F(vec![0.25, 0.5, 0.75, 1.0])),
    ]);
    let px = draw_into_targets(&fs,
        &[98 /* R32_UINT */, R32G32_UINT, R8G8B8A8_UNORM], [0; 4], None);
    assert_eq!(w(&px[0], 20), 3, "location 0, one uint");
    assert_near_bytes(&px[2][20..24], [64, 128, 191, 255], "RGBA8 at location 2 after a vec2");
}

/// `out = tex(binding) sampled at (0.5, 0.5)`: a fragment shader whose
/// descriptor table must hold `binding + 1` slots.
fn build_sample_binding_fs(binding: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v2 = b.type_vector(f32t, 2);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let img = b.type_image(f32t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let simg = b.type_sampled_image(img);
    let ptr_simg = b.type_pointer(None, StorageClass::UniformConstant, simg);
    let tex = b.variable(ptr_simg, None, StorageClass::UniformConstant, None);
    b.decorate(tex, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(tex, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let half = b.constant_bit32(f32t, 0.5f32.to_bits());
    let uv = b.constant_composite(v2, vec![half, half]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let si = b.load(simg, None, tex, None, vec![]).unwrap();
    let c = b.image_sample_implicit_lod(v4, None, si, uv, None, vec![]).unwrap();
    b.store(out, c, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![tex, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// `out = block.arr[i]` with `block` a uniform block (or the push-constant
/// block when `push`) holding `vec4 arr[len]`, and `i` the fragment's
/// window x as an integer: a dynamic index.
fn build_block_dynamic_index_fs(len: u32, push: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let sc = if push { StorageClass::PushConstant } else { StorageClass::Uniform };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let u32t = b.type_int(32, 0);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let len_c = b.constant_bit32(u32t, len);
    let arr = b.type_array(v4, len_c);
    b.decorate(arr, Decoration::ArrayStride, vec![Operand::LiteralBit32(16)]);
    let block = b.type_struct(vec![arr]);
    b.decorate(block, Decoration::Block, vec![]);
    b.member_decorate(block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let ptr_block = b.type_pointer(None, sc, block);
    let ptr_v4 = b.type_pointer(None, sc, v4);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let var = b.variable(ptr_block, None, sc, None);
    if !push {
        b.decorate(var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
        b.decorate(var, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    }
    let coord = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(coord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c0 = b.constant_bit32(i32t, 0);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let fc = b.load(v4, None, coord, None, vec![]).unwrap();
    let x = b.composite_extract(f32t, None, fc, vec![0]).unwrap();
    let i = b.convert_f_to_u(u32t, None, x).unwrap();
    let p = b.access_chain(ptr_v4, None, var, vec![c0, i]).unwrap();
    let v = b.load(v4, None, p, None, vec![]).unwrap();
    b.store(out, v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![var, coord, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A fragment shader reading an image binding past the descriptor table's
/// limit is refused when it is registered, before any draw builds a table.
#[test]
fn tier2_registry_refuses_a_fragment_table_past_its_limit() {
    let (_cache, registry) = tier2_registry();
    assert!(registry.register(&build_sample_binding_fs(3)).is_ok(), "binding 3 is fine");
    let err = registry.register(&build_sample_binding_fs(0xFFFF_FFFE))
        .expect_err("binding 0xFFFFFFFE must be refused");
    assert!(err.to_string().contains("image binding"), "refused for the wrong reason: {err}");
    assert!(registry.register(&build_sample_binding_fs(1024)).is_err(), "binding 1024 is past it");
}

/// A uniform or push-constant access that can reach past its range (16
/// KiB, 128 bytes) at its largest dynamic index is refused; one that stays
/// inside compiles.
#[test]
fn tier2_uniform_and_push_access_is_bounded_by_its_range() {
    let (_cache, registry) = tier2_registry();
    // 1,024 vec4s = exactly 16 KiB: allowed. 1,025 reach past it.
    assert!(registry.register(&build_block_dynamic_index_fs(1024, false)).is_ok());
    let err = registry.register(&build_block_dynamic_index_fs(1025, false))
        .expect_err("a uniform block reaching past 16 KiB must be refused");
    assert!(err.to_string().contains("uniform"), "refused for the wrong reason: {err}");
    assert!(registry.register(&build_block_dynamic_index_fs(1 << 20, false)).is_err());
    // 8 vec4s = 128 bytes of push constants: allowed; 9 are not.
    assert!(registry.register(&build_block_dynamic_index_fs(8, true)).is_ok());
    let err = registry.register(&build_block_dynamic_index_fs(9, true))
        .expect_err("a push block reaching past 128 bytes must be refused");
    assert!(err.to_string().contains("push"), "refused for the wrong reason: {err}");
}

/// A fragment input at a location no output uses does not count as a
/// written colour attachment.
#[test]
fn tier2_backend_a_fragment_input_does_not_mark_an_attachment_written() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in = b.type_pointer(None, StorageClass::Input, v4);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let input = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(input, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let one = b.constant_bit32(f32t, 1.0f32.to_bits());
    let white = b.constant_composite(v4, vec![one, one, one, one]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let _ = b.load(v4, None, input, None, vec![]).unwrap();
    b.store(out, white, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![input, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let fs: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let px = draw_into_targets(&fs, &[R8G8B8A8_UNORM, R32G32_UINT], [5, 6, 0, 0], None);
    assert_eq!(&px[0][20..24], &[255, 255, 255, 255], "location 0 written");
    let w = |p: &[u8], i: usize| u32::from_le_bytes([p[i], p[i + 1], p[i + 2], p[i + 3]]);
    assert_eq!((w(&px[1], 40), w(&px[1], 44)), (5, 6), "attachment 1 keeps its clear");
}

/// A uniform-block descriptor array (`uniform B { vec4 v; } b[2]`) reads
/// through an indexed buffer descriptor that no Tier-2 backend bounds, so
/// registering one is refused. A backend that learns to compile it must
/// bound it first, or this test fails.
#[test]
fn tier2_registry_refuses_a_uniform_block_array() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let u32t = b.type_int(32, 0);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let block = b.type_struct(vec![v4]);
    b.decorate(block, Decoration::Block, vec![]);
    b.member_decorate(block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    let two = b.constant_bit32(u32t, 2);
    let arr = b.type_array(block, two);
    let ptr_arr = b.type_pointer(None, StorageClass::Uniform, arr);
    let ptr_v4 = b.type_pointer(None, StorageClass::Uniform, v4);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let blocks = b.variable(ptr_arr, None, StorageClass::Uniform, None);
    b.decorate(blocks, Decoration::DescriptorSet, vec![Operand::LiteralBit32(0)]);
    b.decorate(blocks, Decoration::Binding, vec![Operand::LiteralBit32(0)]);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c0 = b.constant_bit32(i32t, 0);
    let c1 = b.constant_bit32(i32t, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let p = b.access_chain(ptr_v4, None, blocks, vec![c1, c0]).unwrap();
    let v = b.load(v4, None, p, None, vec![]).unwrap();
    b.store(out, v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![blocks, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let fs: Vec<u8> = b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect();
    let (_cache, registry) = tier2_registry();
    let err = registry.register(&fs).expect_err("a uniform-block array must not compile");
    assert!(err.to_string().contains("LoadIndexed"), "refused for another reason: {err}");
}

/// Vertex-less VS for the `flat` tests. Vertex i sits at
/// x = (i >> 1) - 1, y = 2 (i & 1) - 1; with `clip`, odd vertices are
/// behind the near plane (z = -1). It passes the flat outputs
/// `uint id = i * 0x10001 + 0x7FC00001` (a NaN as a float) at Location 0
/// and `vec4 tint = (i / 4 + 1/8, i / 4 + 1/8, i / 4 + 1/8, 1)` at Location 1.
fn build_flat_vs(clip: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let u32t = b.type_int(32, 0);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![v4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_out_u32 = b.type_pointer(None, StorageClass::Output, u32t);
    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32t);
    let in_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(in_idx, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let out_id = b.variable(ptr_out_u32, None, StorageClass::Output, None);
    b.decorate(out_id, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(out_id, Decoration::Flat, vec![]);
    let out_tint = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out_tint, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    b.decorate(out_tint, Decoration::Flat, vec![]);
    let c0i = b.constant_bit32(i32t, 0);
    let c1i = b.constant_bit32(i32t, 1);
    let c_mul = b.constant_bit32(u32t, 0x10001);
    let c_add = b.constant_bit32(u32t, 0x7FC0_0001);
    let c2f = b.constant_bit32(f32t, 2.0f32.to_bits());
    let c1f = b.constant_bit32(f32t, 1.0f32.to_bits());
    let c0f = b.constant_bit32(f32t, 0.0f32.to_bits());
    let c_quarter = b.constant_bit32(f32t, 0.25f32.to_bits());
    let c_eighth = b.constant_bit32(f32t, 0.125f32.to_bits());
    let c_half = b.constant_bit32(f32t, 0.5f32.to_bits());
    let c_back = b.constant_bit32(f32t, 1.5f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let idx = b.load(i32t, None, in_idx, None, vec![]).unwrap();
    let col = b.shift_right_arithmetic(i32t, None, idx, c1i).unwrap();
    let row = b.bitwise_and(i32t, None, idx, c1i).unwrap();
    let colf = b.convert_s_to_f(f32t, None, col).unwrap();
    let rowf = b.convert_s_to_f(f32t, None, row).unwrap();
    let x = b.f_sub(f32t, None, colf, c1f).unwrap();
    let ym = b.f_mul(f32t, None, rowf, c2f).unwrap();
    let y = b.f_sub(f32t, None, ym, c1f).unwrap();
    let z = if clip {
        let back = b.f_mul(f32t, None, rowf, c_back).unwrap();
        b.f_sub(f32t, None, c_half, back).unwrap()
    } else { c0f };
    let pos = b.composite_construct(v4, None, vec![x, y, z, c1f]).unwrap();
    let dst = b.access_chain(ptr_out_v4, None, pv_var, vec![c0i]).unwrap();
    b.store(dst, pos, None, vec![]).unwrap();
    let iu = b.bitcast(u32t, None, idx).unwrap();
    let m = b.i_mul(u32t, None, iu, c_mul).unwrap();
    let id = b.i_add(u32t, None, m, c_add).unwrap();
    b.store(out_id, id, None, vec![]).unwrap();
    let fi = b.convert_s_to_f(f32t, None, idx).unwrap();
    let q = b.f_mul(f32t, None, fi, c_quarter).unwrap();
    let t = b.f_add(f32t, None, q, c_eighth).unwrap();
    let tint = b.composite_construct(v4, None, vec![t, t, t, c1f]).unwrap();
    b.store(out_tint, tint, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_idx, pv_var, out_id, out_tint]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// FS for the `flat` tests: `flat in uint id` (Location 0) and
/// `flat in vec4 tint` (Location 1) out as `uvec2(id, id)` to slot 0 and
/// `tint` to slot 1.
fn build_flat_fs() -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let u32t = b.type_int(32, 0);
    let v4 = b.type_vector(f32t, 4);
    let uv2 = b.type_vector(u32t, 2);
    let void_fn = b.type_function(void, vec![]);
    let in_u = b.type_pointer(None, StorageClass::Input, u32t);
    let in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let out_uv2 = b.type_pointer(None, StorageClass::Output, uv2);
    let out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let id_in = b.variable(in_u, None, StorageClass::Input, None);
    b.decorate(id_in, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(id_in, Decoration::Flat, vec![]);
    let tint_in = b.variable(in_v4, None, StorageClass::Input, None);
    b.decorate(tint_in, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    b.decorate(tint_in, Decoration::Flat, vec![]);
    let id_out = b.variable(out_uv2, None, StorageClass::Output, None);
    b.decorate(id_out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let tint_out = b.variable(out_v4, None, StorageClass::Output, None);
    b.decorate(tint_out, Decoration::Location, vec![Operand::LiteralBit32(1)]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let id = b.load(u32t, None, id_in, None, vec![]).unwrap();
    let pair = b.composite_construct(uv2, None, vec![id, id]).unwrap();
    b.store(id_out, pair, None, vec![]).unwrap();
    let tint = b.load(v4, None, tint_in, None, vec![]).unwrap();
    b.store(tint_out, tint, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![id_in, tint_in, id_out, tint_out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Draws `count` vertices of `topology` with the flat shaders into an 8×8
/// R32G32_UINT target and an RGBA32F target, by `vkCmdDraw` or through an
/// identity index buffer. Returns both targets' pixels.
fn draw_flat(
    topology: aqueduct_gpu::Tier2PrimitiveTopology,
    count: u32,
    clip: bool,
    indexed: bool,
) -> (Vec<u8>, Vec<u8>) {
    let identity = indexed.then(|| (0..count).collect::<Vec<u32>>());
    draw_flat_with(topology, count, clip, identity)
}

/// [`draw_flat`] through the given 32-bit indices (with primitive restart
/// on), or by `vkCmdDraw` of `count` vertices when there are none.
fn draw_flat_with(
    topology: aqueduct_gpu::Tier2PrimitiveTopology,
    count: u32,
    clip: bool,
    indices: Option<Vec<u32>>,
) -> (Vec<u8>, Vec<u8>) {
    let indexed = indices.is_some();
    use aqueduct_gpu::frame::{
        BindIndexBufCmd, ClearAttachment, ClearAttachmentsCmd, ClearRect, DrawCmd,
        DrawIndexedCmd, FrameBuilder, IndexType, SetViewportCmd,
    };
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_flat_vs(clip)).expect("vs");
    let fs_id = registry.register(&build_flat_fs()).expect("fs");
    let backend = Tier2Backend::new(registry);
    let ids = [
        ResourceId::new(IdNamespace::IcdRuntime, 0xF501),
        ResourceId::new(IdNamespace::IcdRuntime, 0xF502),
    ];
    for (id, fmt) in ids.iter().zip([R32G32_UINT, R32G32B32A32_SFLOAT]) {
        backend.image_created(*id, 8, 8);
        backend.set_image_format(*id, fmt);
    }
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF520);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    backend.bind_pipeline_raster_state(pipeline_id, None, None, &[], None,
        topology, None, indexed);
    let ibuf = ResourceId::new(IdNamespace::IcdRuntime, 0xF530);
    let index_count = indices.as_ref().map_or(0, |v| v.len() as u32);
    if let Some(indices) = &indices {
        let idx: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        backend.buffer_created(ibuf, idx.len() as u64);
        backend.buffer_write_bytes(ibuf, 0, &idx).unwrap();
    }

    let mut fb = FrameBuilder::new(8192);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&ids[0].raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    let mut mrt = Vec::new();
    mrt.extend_from_slice(&1u32.to_le_bytes());
    mrt.extend_from_slice(&ids[1].raw().to_le_bytes());
    fb.push(FrameOp::BindColorAttachments, &mrt).unwrap();
    fb.push_clear_attachments(&ClearAttachmentsCmd {
        attachments: (0..2u32)
            .map(|k| ClearAttachment { aspect_mask: 1, color_attachment: k, clear_value: [0; 16] })
            .collect(),
        rects: vec![ClearRect { x: 0, y: 0, width: 8, height: 8, base_array_layer: 0, layer_count: 1 }],
    }).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    if indexed {
        fb.push_bind_index_buf(BindIndexBufCmd {
            buffer_id: ibuf.raw(), index_type: IndexType::Uint32, offset: 0,
        }).unwrap();
        fb.push_draw_indexed(DrawIndexedCmd {
            index_count, instance_count: 1, first_index: 0,
            vertex_offset: 0, first_instance: 0,
        }).unwrap();
    } else {
        fb.push_draw(DrawCmd { vertex_count: count, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    }
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF521), 1, fb.as_bytes());
    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    (backend.read_image_pixels(ids[0]).unwrap(), backend.read_image_pixels(ids[1]).unwrap())
}

/// `flat` inputs, integer and float, take the provoking vertex's value
/// bit for bit (Vulkan's first-vertex rule: list triangle t's vertex 3t,
/// strip's t, fan's t + 1), for direct and indexed draws and for a
/// triangle the near plane cuts into a fan of pieces. The integers are
/// NaNs as floats, so arithmetic on them would show.
#[test]
fn tier2_backend_flat_inputs_take_the_provoking_vertex_unchanged() {
    use aqueduct_gpu::Tier2PrimitiveTopology as T;
    let id_of = |i: u32| i.wrapping_mul(0x10001).wrapping_add(0x7FC0_0001);
    let tint_of = |i: u32| (i as f32) * 0.25 + 0.125;
    let cases: [(&str, T, u32, bool, Vec<u32>); 4] = [
        ("list", T::TriangleList, 6, false, vec![0, 3]),
        ("strip", T::TriangleStrip, 6, false, vec![0, 1, 2, 3]),
        // The fan's triangle 1 lies under triangle 2, so vertex 2 never shows.
        ("fan", T::TriangleFan, 6, false, vec![1, 3, 4]),
        ("clipped list", T::TriangleList, 3, true, vec![0]),
    ];
    for (name, topology, count, clip, provoking) in cases {
        for indexed in [false, true] {
            let what = format!("{name}{}", if indexed { ", indexed" } else { "" });
            let (ids, tints) = draw_flat(topology, count, clip, indexed);
            let mut seen = std::collections::BTreeSet::new();
            for p in 0..64 {
                let id = u32::from_le_bytes(ids[p * 8..p * 8 + 4].try_into().unwrap());
                if id == 0 { continue; }
                let v = provoking.iter().copied().find(|&v| id_of(v) == id)
                    .unwrap_or_else(|| panic!("{what}: pixel {p} has id {id:#x}, \
                        no provoking vertex's"));
                assert_eq!(&ids[p * 8 + 4..p * 8 + 8], &id.to_le_bytes(), "{what}: pixel {p}");
                for c in 0..3 {
                    let got = f32::from_le_bytes(tints[p * 16 + c * 4..p * 16 + c * 4 + 4]
                        .try_into().unwrap());
                    assert_eq!(got.to_bits(), tint_of(v).to_bits(),
                        "{what}: pixel {p} tint {got}, vertex {v}'s is {}", tint_of(v));
                }
                seen.insert(v);
            }
            assert_eq!(seen.len(), provoking.len(),
                "{what}: only vertices {seen:?} of {provoking:?} were seen");
        }
    }
    // A restart starts a strip and a fan afresh: the fan takes a new origin
    // (an old one would show vertex 4). A strip's provoking vertex is the
    // first of its window whatever the parity, so the strip case checks
    // only that the window restarts.
    const R: u32 = u32::MAX;
    let restarts: [(&str, T, Vec<u32>, Vec<u32>); 2] = [
        ("strip with a restart", T::TriangleStrip, vec![0, 1, 2, R, 2, 3, 4, 5], vec![0, 2, 3]),
        ("fan with a restart", T::TriangleFan, vec![0, 1, 3, R, 4, 5, 3, 2], vec![1, 3, 5]),
    ];
    for (what, topology, indices, provoking) in restarts {
        let (ids, tints) = draw_flat_with(topology, 0, false, Some(indices));
        let mut seen = std::collections::BTreeSet::new();
        for p in 0..64 {
            let id = u32::from_le_bytes(ids[p * 8..p * 8 + 4].try_into().unwrap());
            if id == 0 { continue; }
            let v = (0..6).find(|&v| id_of(v) == id)
                .unwrap_or_else(|| panic!("{what}: pixel {p} has id {id:#x}"));
            let got = f32::from_le_bytes(tints[p * 16..p * 16 + 4].try_into().unwrap());
            assert_eq!(got.to_bits(), tint_of(v).to_bits(), "{what}: pixel {p}");
            seen.insert(v);
        }
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), provoking,
            "{what}: the provoking vertices seen");
    }
}

/// A shader with `n` vec4 Location varyings: a vertex shader writing them
/// (with gl_Position), or a fragment shader reading them all into its one
/// output.
fn build_vec4_varyings(fragment: bool, n: u32) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let one = b.constant_bit32(f32t, 1.0f32.to_bits());
    let ones = b.constant_composite(v4, vec![one, one, one, one]);
    let class = if fragment { StorageClass::Input } else { StorageClass::Output };
    let ptr = b.type_pointer(None, class, v4);
    let vars: Vec<_> = (0..n).map(|loc| {
        let v = b.variable(ptr, None, class, None);
        b.decorate(v, Decoration::Location, vec![Operand::LiteralBit32(loc)]);
        v
    }).collect();
    let mut iface = vars.clone();
    let out_ptr = b.type_pointer(None, StorageClass::Output, v4);
    let extra = b.variable(out_ptr, None, StorageClass::Output, None);
    if fragment {
        b.decorate(extra, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    } else {
        b.decorate(extra, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    }
    iface.push(extra);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    if fragment {
        let mut acc = ones;
        for v in &vars {
            let x = b.load(v4, None, *v, None, vec![]).unwrap();
            acc = b.f_add(v4, None, acc, x).unwrap();
        }
        b.store(extra, acc, None, vec![]).unwrap();
    } else {
        for v in &vars { b.store(*v, ones, None, vec![]).unwrap(); }
        b.store(extra, ones, None, vec![]).unwrap();
    }
    b.ret().unwrap();
    b.end_function().unwrap();
    let model = if fragment { ExecutionModel::Fragment } else { ExecutionModel::Vertex };
    b.entry_point(model, main, "main", iface);
    if fragment { b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]); }
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Varyings past the driver's 64 components (256 bytes) are refused when
/// the shader is registered, in either stage; 64 components register.
#[test]
fn tier2_registry_refuses_varyings_past_their_limit() {
    let (_cache, registry) = tier2_registry();
    for fragment in [false, true] {
        assert!(registry.register(&build_vec4_varyings(fragment, 16)).is_ok(),
            "16 vec4s (fragment {fragment}) are within the limit");
        let err = registry.register(&build_vec4_varyings(fragment, 17))
            .expect_err("17 vec4s must be refused");
        assert!(err.to_string().contains("at most 256"), "refused for the wrong reason: {err}");
    }
}

/// A fragment shader reading more varyings than the vertex shader writes
/// reads zeros past them, not past the end of the block (with 16 inputs
/// and a VS writing none, white plus zeros is white).
#[test]
fn tier2_backend_fragment_inputs_past_the_vertex_outputs_read_zero() {
    let fs = build_vec4_varyings(true, 16);
    let px = draw_into_targets(&fs, &[R32G32B32A32_SFLOAT], [0; 4], None);
    let got: Vec<f32> = px[0][80..96].chunks_exact(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect();
    assert_eq!(got, vec![1.0; 4]);
}

/// A varying array (`out float x[8]` / `in float x[8]`) indexed at 1000 +
/// a builtin can't reach past the varying block: the block's layout has no
/// size for an array, so the module is refused.
#[test]
fn tier2_backend_a_varying_array_indexed_past_its_end_stays_in_bounds() {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let build = |fragment: bool| -> Vec<u8> {
        let mut b = rspirv::dr::Builder::new();
        b.set_version(1, 0);
        b.capability(Capability::Shader);
        b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
        let void = b.type_void();
        let f32t = b.type_float(32, None);
        let i32t = b.type_int(32, 1);
        let u32t = b.type_int(32, 0);
        let v4 = b.type_vector(f32t, 4);
        let eight = b.constant_bit32(u32t, 8);
        let arr = b.type_array(f32t, eight);
        let void_fn = b.type_function(void, vec![]);
        let class = if fragment { StorageClass::Input } else { StorageClass::Output };
        let arr_ptr = b.type_pointer(None, class, arr);
        let elem_ptr = b.type_pointer(None, class, f32t);
        let x = b.variable(arr_ptr, None, class, None);
        b.decorate(x, Decoration::Location, vec![Operand::LiteralBit32(0)]);
        let thousand = b.constant_bit32(i32t, 1000);
        let one = b.constant_bit32(f32t, 1.0f32.to_bits());
        // The index is dynamic: 1000 + gl_VertexIndex, or 1000 + FragCoord.x.
        let (seed, seed_ty) = if fragment {
            let p = b.type_pointer(None, StorageClass::Input, v4);
            let v = b.variable(p, None, StorageClass::Input, None);
            b.decorate(v, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
            (v, v4)
        } else {
            let p = b.type_pointer(None, StorageClass::Input, i32t);
            let v = b.variable(p, None, StorageClass::Input, None);
            b.decorate(v, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
            (v, i32t)
        };
        let ones = b.constant_composite(v4, vec![one, one, one, one]);
        let out_ptr = b.type_pointer(None, StorageClass::Output, v4);
        let out = b.variable(out_ptr, None, StorageClass::Output, None);
        if fragment {
            b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
        } else {
            b.decorate(out, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
        }
        let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
        b.begin_block(None).unwrap();
        let loaded = b.load(seed_ty, None, seed, None, vec![]).unwrap();
        let base = if fragment {
            let fx = b.composite_extract(f32t, None, loaded, vec![0]).unwrap();
            b.convert_f_to_s(i32t, None, fx).unwrap()
        } else { loaded };
        let far = b.i_add(i32t, None, base, thousand).unwrap();
        let p = b.access_chain(elem_ptr, None, x, vec![far]).unwrap();
        if fragment {
            let v = b.load(f32t, None, p, None, vec![]).unwrap();
            let c = b.composite_construct(v4, None, vec![v, one, one, one]).unwrap();
            b.store(out, c, None, vec![]).unwrap();
        } else {
            b.store(p, one, None, vec![]).unwrap();
            b.store(out, ones, None, vec![]).unwrap();
        }
        b.ret().unwrap();
        b.end_function().unwrap();
        let model = if fragment { ExecutionModel::Fragment } else { ExecutionModel::Vertex };
        b.entry_point(model, main, "main", vec![x, out, seed]);
        if fragment { b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]); }
        b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
    };
    let (_cache, registry) = tier2_registry();
    for fragment in [false, true] {
        let err = registry.register(&build(fragment))
            .expect_err("a varying array must be refused");
        assert!(err.to_string().contains("no varying layout"),
            "fragment {fragment}: refused for the wrong reason: {err}");
    }
}

/// The registry's per-shader answers last only as long as the shader:
/// asking about an id it doesn't hold caches nothing, and forgetting a
/// shader drops every answer about it, so a register-and-forget loop
/// keeps the caches bounded.
#[test]
fn tier2_registry_caches_only_what_it_holds() {
    let (_cache, registry) = tier2_registry();
    for raw in 1_000..1_100 {
        let id = aqueduct_gpu_host::tier2_registry::Tier2ShaderId(raw);
        let _ = (registry.fs_input_bytes(id), registry.fs_table_use(id),
            registry.fs_color_slots(id), registry.fs_flat_lanes(id),
            registry.fs_pixel_invariant(id), registry.fs_texblit(id),
            registry.vs_varying_bytes(id));
    }
    assert_eq!(registry.cached_answer_count(), 0, "answers about unknown ids were kept");
    for _ in 0..3 {
        let id = registry.register(&build_flat_fs()).expect("fs");
        let _ = (registry.fs_input_bytes(id), registry.fs_table_use(id),
            registry.fs_color_slots(id), registry.fs_flat_lanes(id),
            registry.fs_pixel_invariant(id), registry.fs_texblit(id));
        assert!(registry.cached_answer_count() >= 6, "the answers were not cached");
        registry.forget(id);
        assert_eq!(registry.cached_answer_count(), 0, "forget left answers behind");
    }
}

/// `uniform U { vec4 head; vec4 tail; }` with `tail` at byte 64: the type
/// of every block in the two-set test.
fn declare_two_vec4_block(b: &mut rspirv::dr::Builder, v4: u32) -> u32 {
    use rspirv::dr::Operand;
    use rspirv::spirv::Decoration;
    let block = b.type_struct(vec![v4, v4]);
    b.member_decorate(block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.member_decorate(block, 1, Decoration::Offset, vec![Operand::LiteralBit32(64)]);
    b.decorate(block, Decoration::Block, vec![]);
    block
}

/// A uniform block variable at `(set, binding)`.
fn uniform_block_var(b: &mut rspirv::dr::Builder, block: u32, set: u32, binding: u32) -> u32 {
    use rspirv::dr::Operand;
    use rspirv::spirv::{Decoration, StorageClass};
    let ptr = b.type_pointer(None, StorageClass::Uniform, block);
    let var = b.variable(ptr, None, StorageClass::Uniform, None);
    b.decorate(var, Decoration::DescriptorSet, vec![Operand::LiteralBit32(set)]);
    b.decorate(var, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
    var
}

/// Vertex shader of the two-set test: a full-screen triangle passing the
/// flat `vec4(frame.tail.x, joints.tail.y, 0, 0)`, with `frame` at set 0
/// binding 0 and `joints` at set 2 binding 0.
fn build_two_set_vs() -> Vec<u8> {
    build_two_set_vs_with(false)
}

/// [`build_two_set_vs`], or with `far` its set 2 block is
/// `uniform Joints { vec4 m[1024]; }` (exactly 16 KiB, the last block) and
/// the second lane is `m[gl_VertexIndex + 100000].y`.
fn build_two_set_vs_with(far: bool) -> Vec<u8> {
    build_two_set_vs_at(far.then_some(100_000))
}

/// [`build_two_set_vs_with`] with the index `gl_VertexIndex + by`.
fn build_two_set_vs_at(far_by: Option<i32>) -> Vec<u8> {
    let far = far_by.is_some();
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let per_vertex = b.type_struct(vec![v4]);
    b.member_decorate(per_vertex, 0, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::Position)]);
    b.member_decorate(per_vertex, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.decorate(per_vertex, Decoration::Block, vec![]);
    let block = declare_two_vec4_block(&mut b, v4);
    let frame = uniform_block_var(&mut b, block, 0, 0);
    let u32t = b.type_int(32, 0);
    let c1024 = b.constant_bit32(u32t, 1024);
    let arr = b.type_array(v4, c1024);
    b.decorate(arr, Decoration::ArrayStride, vec![Operand::LiteralBit32(16)]);
    let joints_block = b.type_struct(vec![arr]);
    b.member_decorate(joints_block, 0, Decoration::Offset, vec![Operand::LiteralBit32(0)]);
    b.decorate(joints_block, Decoration::Block, vec![]);
    let joints = uniform_block_var(&mut b, if far { joints_block } else { block }, 2, 0);
    let c_far = b.constant_bit32(i32t, far_by.unwrap_or(0) as u32);
    let ptr_pv = b.type_pointer(None, StorageClass::Output, per_vertex);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_uni_f32 = b.type_pointer(None, StorageClass::Uniform, f32t);
    let ptr_in_i32 = b.type_pointer(None, StorageClass::Input, i32t);
    let in_idx = b.variable(ptr_in_i32, None, StorageClass::Input, None);
    b.decorate(in_idx, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::VertexIndex)]);
    let pv_var = b.variable(ptr_pv, None, StorageClass::Output, None);
    let out = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(out, Decoration::Flat, vec![]);
    let c0i = b.constant_bit32(i32t, 0);
    let c1i = b.constant_bit32(i32t, 1);
    let c2i = b.constant_bit32(i32t, 2);
    let c4f = b.constant_bit32(f32t, 4.0f32.to_bits());
    let c1f = b.constant_bit32(f32t, 1.0f32.to_bits());
    let c0f = b.constant_bit32(f32t, 0.0f32.to_bits());
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    // Vertex i at (4 (i & 1) - 1, 2 (i & 2) - 1): covers the viewport.
    let idx = b.load(i32t, None, in_idx, None, vec![]).unwrap();
    let xi = b.bitwise_and(i32t, None, idx, c1i).unwrap();
    let yi = b.bitwise_and(i32t, None, idx, c2i).unwrap();
    let xf = b.convert_s_to_f(f32t, None, xi).unwrap();
    let yf = b.convert_s_to_f(f32t, None, yi).unwrap();
    let xs = b.f_mul(f32t, None, xf, c4f).unwrap();
    let ys = b.f_add(f32t, None, yf, yf).unwrap();
    let x = b.f_sub(f32t, None, xs, c1f).unwrap();
    let y = b.f_sub(f32t, None, ys, c1f).unwrap();
    let pos = b.composite_construct(v4, None, vec![x, y, c0f, c1f]).unwrap();
    let dst = b.access_chain(ptr_out_v4, None, pv_var, vec![c0i]).unwrap();
    b.store(dst, pos, None, vec![]).unwrap();
    let px = b.access_chain(ptr_uni_f32, None, frame, vec![c1i, c0i]).unwrap();
    let fx = b.load(f32t, None, px, None, vec![]).unwrap();
    let py = if far {
        let i = b.i_add(i32t, None, idx, c_far).unwrap();
        b.access_chain(ptr_uni_f32, None, joints, vec![c0i, i, c1i]).unwrap()
    } else {
        b.access_chain(ptr_uni_f32, None, joints, vec![c1i, c1i]).unwrap()
    };
    let jy = b.load(f32t, None, py, None, vec![]).unwrap();
    let v = b.composite_construct(v4, None, vec![fx, jy, c0f, c0f]).unwrap();
    b.store(out, v, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Vertex, main, "main", vec![in_idx, pv_var, out]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Fragment shader of the two-set test: `vec4(v.x, v.y, frame.tail.z,
/// frame.tail.w)` with `frame` at set 0 binding 0; with `table`, it also
/// adds `dFdx(v.x)` (zero: `v` is flat) to `w`, so its uniforms argument
/// is the descriptor table.
fn build_two_set_fs(table: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let block = declare_two_vec4_block(&mut b, v4);
    let frame = uniform_block_var(&mut b, block, 0, 0);
    let ptr_in_v4 = b.type_pointer(None, StorageClass::Input, v4);
    let ptr_out_v4 = b.type_pointer(None, StorageClass::Output, v4);
    let ptr_uni_f32 = b.type_pointer(None, StorageClass::Uniform, f32t);
    let input = b.variable(ptr_in_v4, None, StorageClass::Input, None);
    b.decorate(input, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    b.decorate(input, Decoration::Flat, vec![]);
    let out = b.variable(ptr_out_v4, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let c1i = b.constant_bit32(i32t, 1);
    let c2i = b.constant_bit32(i32t, 2);
    let c3i = b.constant_bit32(i32t, 3);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let v = b.load(v4, None, input, None, vec![]).unwrap();
    let vx = b.composite_extract(f32t, None, v, vec![0]).unwrap();
    let vy = b.composite_extract(f32t, None, v, vec![1]).unwrap();
    let pz = b.access_chain(ptr_uni_f32, None, frame, vec![c1i, c2i]).unwrap();
    let fz = b.load(f32t, None, pz, None, vec![]).unwrap();
    let pw = b.access_chain(ptr_uni_f32, None, frame, vec![c1i, c3i]).unwrap();
    let mut fw = b.load(f32t, None, pw, None, vec![]).unwrap();
    if table {
        let d = b.d_pdx(f32t, None, vx).unwrap();
        fw = b.f_add(f32t, None, fw, d).unwrap();
    }
    let colour = b.composite_construct(v4, None, vec![vx, vy, fz, fw]).unwrap();
    b.store(out, colour, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![input, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    b.module().assemble().iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Uniform blocks are told apart by set as well as binding: a vertex
/// shader reading set 0 binding 0 and set 2 binding 0 sees each block's
/// own bytes, and so does a fragment shader reading set 0 binding 0
/// whether or not its uniforms argument is the descriptor table. Set 2's
/// buffer is bound at an offset of 256 bytes, which the block starts at.
#[test]
fn tier2_backend_uniform_blocks_are_told_apart_by_set() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let tail = |v: [f32; 4]| -> Vec<u8> {
        let mut bytes = vec![0u8; 80];
        for (k, f) in v.iter().enumerate() {
            bytes[64 + k * 4..68 + k * 4].copy_from_slice(&f.to_le_bytes());
        }
        bytes
    };
    for table in [false, true] {
        let (_cache, registry) = tier2_registry();
        let vs_id = registry.register(&build_two_set_vs()).expect("vs");
        let fs_id = registry.register(&build_two_set_fs(table)).expect("fs");
        let backend = Tier2Backend::new(registry);
        let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF601);
        let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF602);
        let frame_buf = ResourceId::new(IdNamespace::IcdRuntime, 0xF603);
        let joints_buf = ResourceId::new(IdNamespace::IcdRuntime, 0xF604);
        backend.image_created(image_id, 8, 8);
        backend.set_image_format(image_id, R32G32B32A32_SFLOAT);
        backend.bind_pipeline_vs(pipeline_id, vs_id);
        backend.bind_pipeline(pipeline_id, fs_id);
        let frame = tail([1.5, 2.5, 3.5, 4.5]);
        backend.buffer_created(frame_buf, frame.len() as u64);
        backend.buffer_write_bytes(frame_buf, 0, &frame).unwrap();
        let mut joints = vec![0u8; 256];
        joints.extend_from_slice(&tail([10.0, 20.0, 30.0, 40.0]));
        backend.buffer_created(joints_buf, joints.len() as u64);
        backend.buffer_write_bytes(joints_buf, 0, &joints).unwrap();

        // One BindDescriptors a set: {set, 1 write: binding 0,
        // UNIFORM_BUFFER (6), buffer, image 0, sampler 0, offset, range}.
        let bind = |set: u32, buf: ResourceId, offset: u64| {
            let mut d = Vec::new();
            for w in [set, 1, 0, 6, buf.raw(), 0, 0] {
                d.extend_from_slice(&w.to_le_bytes());
            }
            d.extend_from_slice(&offset.to_le_bytes());
            d.extend_from_slice(&u64::MAX.to_le_bytes());
            d
        };
        let mut fb = FrameBuilder::new(4096);
        let mut begin = [0u8; 12];
        begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
        fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
        fb.push(FrameOp::BindDescriptors, &bind(0, frame_buf, 0)).unwrap();
        fb.push(FrameOp::BindDescriptors, &bind(2, joints_buf, 256)).unwrap();
        fb.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF605), 1, fb.as_bytes());

        assert_eq!(backend.draw_count(), 1, "table {table}: the draw was skipped");
        let px = backend.read_image_pixels(image_id).unwrap();
        let want: Vec<u32> = [1.5f32, 20.0, 3.5, 4.5].iter().map(|f| f.to_bits()).collect();
        for (x, y) in [(0, 0), (5, 3), (7, 7)] {
            let got: Vec<f32> = texel_words(&px, 16, 8, x, y).into_iter().map(f32::from_bits).collect();
            assert_eq!(texel_words(&px, 16, 8, x, y), want,
                "table {table}: colour at ({x},{y}) is {got:?}, want (1.5, 20, 3.5, 4.5)");
        }
    }
}

/// A dynamic index past either end of a uniform array in the last block a
/// stage reads (`m[gl_VertexIndex + 100000]` and `m[gl_VertexIndex -
/// 100000]` of `vec4 m[1024]`, set 2) reads the array's last element: the
/// clamp compares the index unsigned, so a negative one is past the end
/// too. Never past the blocks the host passes.
#[test]
fn tier2_backend_a_uniform_index_past_its_array_reads_in_bounds() {
    for by in [100_000, -100_000] {
        uniform_index_past_its_array(by);
    }
}

fn uniform_index_past_its_array(by: i32) {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_two_set_vs_at(Some(by))).expect("vs");
    let fs_id = registry.register(&build_two_set_fs(false)).expect("fs");
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF611);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF612);
    let frame_buf = ResourceId::new(IdNamespace::IcdRuntime, 0xF613);
    let joints_buf = ResourceId::new(IdNamespace::IcdRuntime, 0xF614);
    backend.image_created(image_id, 8, 8);
    backend.set_image_format(image_id, R32G32B32A32_SFLOAT);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let mut frame = vec![0u8; 80];
    for (k, f) in [1.5f32, 2.5, 3.5, 4.5].iter().enumerate() {
        frame[64 + k * 4..68 + k * 4].copy_from_slice(&f.to_le_bytes());
    }
    backend.buffer_created(frame_buf, 80);
    backend.buffer_write_bytes(frame_buf, 0, &frame).unwrap();
    let mut joints = vec![0u8; 16384];
    joints[1023 * 16 + 4..1023 * 16 + 8].copy_from_slice(&7.0f32.to_le_bytes());
    backend.buffer_created(joints_buf, joints.len() as u64);
    backend.buffer_write_bytes(joints_buf, 0, &joints).unwrap();

    let bind = |set: u32, buf: ResourceId| {
        let mut d = Vec::new();
        for w in [set, 1, 0, 6, buf.raw(), 0, 0] {
            d.extend_from_slice(&w.to_le_bytes());
        }
        d.extend_from_slice(&0u64.to_le_bytes());
        d.extend_from_slice(&u64::MAX.to_le_bytes());
        d
    };
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::BindDescriptors, &bind(0, frame_buf)).unwrap();
    fb.push(FrameOp::BindDescriptors, &bind(2, joints_buf)).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF615), 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    let px = backend.read_image_pixels(image_id).unwrap();
    let want: Vec<u32> = [1.5f32, 7.0, 3.5, 4.5].iter().map(|f| f.to_bits()).collect();
    for (x, y) in [(0, 0), (5, 3), (7, 7)] {
        assert_eq!(texel_words(&px, 16, 8, x, y), want, "index + {by}: colour at ({x},{y})");
    }
}

/// A `BindDescriptors` whose body is shorter than the writes it counts is
/// ignored whole: no write of it lands, and the blocks bound before it
/// stay.
#[test]
fn tier2_backend_a_short_bind_descriptors_is_ignored_whole() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_two_set_vs()).expect("vs");
    let fs_id = registry.register(&build_two_set_fs(false)).expect("fs");
    let backend = Tier2Backend::new(registry);
    let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF621);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF622);
    let good = ResourceId::new(IdNamespace::IcdRuntime, 0xF623);
    let bad = ResourceId::new(IdNamespace::IcdRuntime, 0xF624);
    backend.image_created(image_id, 8, 8);
    backend.set_image_format(image_id, R32G32B32A32_SFLOAT);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);
    let tail = |v: f32| -> Vec<u8> {
        let mut bytes = vec![0u8; 80];
        for k in 0..4 { bytes[64 + k * 4..68 + k * 4].copy_from_slice(&v.to_le_bytes()); }
        bytes
    };
    for (id, v) in [(good, 1.0f32), (bad, 9.0)] {
        backend.buffer_created(id, 80);
        backend.buffer_write_bytes(id, 0, &tail(v)).unwrap();
    }
    // Two writes counted, one and a half present: binding 0 = `bad`.
    let body = |set: u32, buf: ResourceId, count: u32, cut: usize| {
        let mut d = Vec::new();
        for w in [set, count, 0, 6, buf.raw(), 0, 0] {
            d.extend_from_slice(&w.to_le_bytes());
        }
        d.extend_from_slice(&0u64.to_le_bytes());
        d.extend_from_slice(&u64::MAX.to_le_bytes());
        d.extend(std::iter::repeat_n(0u8, cut));
        d
    };
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::BindDescriptors, &body(0, good, 1, 0)).unwrap();
    fb.push(FrameOp::BindDescriptors, &body(2, good, 1, 0)).unwrap();
    fb.push(FrameOp::BindDescriptors, &body(0, bad, 2, 18)).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF625), 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    let px = backend.read_image_pixels(image_id).unwrap();
    assert_eq!(texel_words(&px, 16, 8, 3, 3), vec![1.0f32.to_bits(); 4],
        "a write of the short body landed");
}

/// `out = Σ texture(s_k, (0.5, 0.5))` over `images`, each a combined image
/// sampler at its `(set, binding)`.
fn build_sample_sets_fs(images: &[(u32, u32)]) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, Capability, Decoration, Dim, ExecutionMode, ExecutionModel,
        FunctionControl, ImageFormat, MemoryModel, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, 0);
    b.capability(Capability::Shader);
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let f32t = b.type_float(32, None);
    let v2 = b.type_vector(f32t, 2);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let img = b.type_image(f32t, Dim::Dim2D, 0, 0, 0, 1, ImageFormat::Unknown, None);
    let simg = b.type_sampled_image(img);
    let ptr_simg = b.type_pointer(None, StorageClass::UniformConstant, simg);
    let vars: Vec<u32> = images.iter().map(|&(set, binding)| {
        let v = b.variable(ptr_simg, None, StorageClass::UniformConstant, None);
        b.decorate(v, Decoration::DescriptorSet, vec![Operand::LiteralBit32(set)]);
        b.decorate(v, Decoration::Binding, vec![Operand::LiteralBit32(binding)]);
        v
    }).collect();
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let half = b.constant_bit32(f32t, 0.5f32.to_bits());
    let uv = b.constant_composite(v2, vec![half, half]);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let mut sum = None;
    for &v in &vars {
        let si = b.load(simg, None, v, None, vec![]).unwrap();
        let c = b.image_sample_implicit_lod(v4, None, si, uv, None, vec![]).unwrap();
        sum = Some(match sum { None => c, Some(s) => b.f_add(v4, None, s, c).unwrap() });
    }
    b.store(out, sum.unwrap(), None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    let mut iface = vars.clone();
    iface.push(out);
    b.entry_point(ExecutionModel::Fragment, main, "main", iface);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Images are told apart by set: set 0 binding 1 (red), and set 1
/// bindings 0 (green) and 1 (blue), each read once and summed, give white
/// with no alpha. Set 1's binding 1 must not take set 0's binding 1's
/// place, and binding set 1 after set 0 keeps set 0's image.
#[test]
fn tier2_backend_sampled_images_are_told_apart_by_set() {
    use aqueduct_gpu::frame::{DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;

    let (_cache, registry) = tier2_registry();
    let vs_id = registry.register(&build_fullscreen_tri_vs()).expect("vs");
    let fs_id = registry.register(&build_sample_sets_fs(&[(0, 1), (1, 0), (1, 1)])).expect("fs");
    let backend = Tier2Backend::new(registry);
    let target = ResourceId::new(IdNamespace::IcdRuntime, 0xF701);
    let pipeline_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF702);
    let sampler = ResourceId::new(IdNamespace::IcdRuntime, 0xF703);
    let red = ResourceId::new(IdNamespace::IcdRuntime, 0xF704);
    let green = ResourceId::new(IdNamespace::IcdRuntime, 0xF705);
    let blue = ResourceId::new(IdNamespace::IcdRuntime, 0xF706);
    backend.image_created(target, 8, 8);
    backend.set_image_format(target, R32G32B32A32_SFLOAT);
    for (id, texel) in [(red, [255u8, 0, 0, 0]), (green, [0, 255, 0, 0]), (blue, [0, 0, 255, 0])] {
        backend.image_created(id, 1, 1);
        backend.set_image_format(id, 37); // R8G8B8A8_UNORM
        backend.image_write_pixels(id, 4, &texel).expect("texel");
    }
    backend.sampler_created(sampler, 0, 0, 0, [0; 3], 1.0, 0.0, 0.0, 0, 0);
    backend.bind_pipeline_vs(pipeline_id, vs_id);
    backend.bind_pipeline(pipeline_id, fs_id);

    // {set, count, then per write: binding, COMBINED_IMAGE_SAMPLER (1),
    // buffer 0, image, sampler, offset, range}.
    let bind = |set: u32, writes: &[(u32, ResourceId)]| {
        let mut d = Vec::new();
        d.extend_from_slice(&set.to_le_bytes());
        d.extend_from_slice(&(writes.len() as u32).to_le_bytes());
        for &(binding, image) in writes {
            for w in [binding, 1, 0, image.raw(), sampler.raw()] {
                d.extend_from_slice(&w.to_le_bytes());
            }
            d.extend_from_slice(&0u64.to_le_bytes());
            d.extend_from_slice(&0u64.to_le_bytes());
        }
        d
    };
    let mut fb = FrameBuilder::new(4096);
    let mut begin = [0u8; 12];
    begin[..4].copy_from_slice(&target.raw().to_le_bytes());
    fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
    fb.push(FrameOp::BindPipeline, &pipeline_id.raw().to_le_bytes()).unwrap();
    fb.push(FrameOp::BindDescriptors, &bind(0, &[(1, red)])).unwrap();
    fb.push(FrameOp::BindDescriptors, &bind(1, &[(0, green), (1, blue)])).unwrap();
    fb.push_set_viewport(SetViewportCmd {
        x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
    }).unwrap();
    fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
    fb.push(FrameOp::EndRenderPass, &[]).unwrap();
    backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF707), 1, fb.as_bytes());

    assert_eq!(backend.draw_count(), 1, "the draw was skipped");
    let px = backend.read_image_pixels(target).unwrap();
    for (x, y) in [(0, 0), (4, 4), (7, 7)] {
        let got: Vec<f32> = texel_words(&px, 16, 8, x, y).into_iter().map(f32::from_bits).collect();
        assert_eq!(got, vec![1.0, 1.0, 1.0, 0.0], "colour at ({x},{y})");
    }
}

/// `out = (0, g, 0, 1)` where `gl_FragCoord.x` falls in an even column,
/// `discard` in an odd one (`demoteToHelperInvocation()`, which runs on,
/// when `demote`); `g` is `dFdx(gl_FragCoord.x)` (1) when `derivative`,
/// else 1, taken before the discard.
fn build_discard_odd_columns_fs(derivative: bool, demote: bool) -> Vec<u8> {
    use rspirv::binary::Assemble;
    use rspirv::dr::Operand;
    use rspirv::spirv::{
        AddressingModel, BuiltIn, Capability, Decoration, ExecutionMode, ExecutionModel,
        FunctionControl, MemoryModel, SelectionControl, StorageClass,
    };
    let mut b = rspirv::dr::Builder::new();
    b.set_version(1, if demote { 6 } else { 0 });
    b.capability(Capability::Shader);
    if demote {
        b.capability(Capability::DemoteToHelperInvocation);
    }
    b.memory_model(AddressingModel::Logical, MemoryModel::GLSL450);
    let void = b.type_void();
    let boolt = b.type_bool();
    let f32t = b.type_float(32, None);
    let i32t = b.type_int(32, 1);
    let v4 = b.type_vector(f32t, 4);
    let void_fn = b.type_function(void, vec![]);
    let ptr_in = b.type_pointer(None, StorageClass::Input, v4);
    let coord = b.variable(ptr_in, None, StorageClass::Input, None);
    b.decorate(coord, Decoration::BuiltIn, vec![Operand::BuiltIn(BuiltIn::FragCoord)]);
    let ptr_out = b.type_pointer(None, StorageClass::Output, v4);
    let out = b.variable(ptr_out, None, StorageClass::Output, None);
    b.decorate(out, Decoration::Location, vec![Operand::LiteralBit32(0)]);
    let zero = b.constant_bit32(f32t, 0.0f32.to_bits());
    let one = b.constant_bit32(f32t, 1.0f32.to_bits());
    let one_i = b.constant_bit32(i32t, 1);
    let main = b.begin_function(void, None, FunctionControl::NONE, void_fn).unwrap();
    b.begin_block(None).unwrap();
    let fc = b.load(v4, None, coord, None, vec![]).unwrap();
    let x = b.composite_extract(f32t, None, fc, vec![0]).unwrap();
    let g = if derivative { b.d_pdx(f32t, None, x).unwrap() } else { one };
    let xi = b.convert_f_to_s(i32t, None, x).unwrap();
    let odd_bit = b.bitwise_and(i32t, None, xi, one_i).unwrap();
    let odd = b.i_equal(boolt, None, odd_bit, one_i).unwrap();
    let kill = b.id();
    let keep = b.id();
    b.selection_merge(keep, SelectionControl::NONE).unwrap();
    b.branch_conditional(odd, kill, keep, vec![]).unwrap();
    b.begin_block(Some(kill)).unwrap();
    if demote {
        // Not a terminator (rspirv files it with them): insert it bare.
        b.insert_into_block(rspirv::dr::InsertPoint::End, rspirv::dr::Instruction::new(
            rspirv::spirv::Op::DemoteToHelperInvocation, None, None, vec![])).unwrap();
        b.branch(keep).unwrap();
    } else {
        b.kill().unwrap();
    }
    b.begin_block(Some(keep)).unwrap();
    let c = b.composite_construct(v4, None, vec![zero, g, zero, one]).unwrap();
    b.store(out, c, None, vec![]).unwrap();
    b.ret().unwrap();
    b.end_function().unwrap();
    b.entry_point(ExecutionModel::Fragment, main, "main", vec![coord, out]);
    b.execution_mode(main, ExecutionMode::OriginUpperLeft, vec![]);
    let words: Vec<u32> = b.module().assemble();
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// A discarded fragment changes nothing: green at z 0.3 discards its odd
/// columns, so blue at z 0.7 drawn after (depth LESS, written) shows
/// there and only there. With `dFdx` taken before the discard, a
/// neighbour's discard in the same 2x2 quad does not drop the pixel; a
/// demoted fragment is dropped as a discarded one is. In the stencil case
/// green writes stencil 1 and blue, with no depth test, draws where
/// stencil is still 0: again only the odd columns.
#[test]
fn tier2_backend_a_discarded_fragment_leaves_colour_and_depth_alone() {
    use aqueduct_gpu::frame::{BindVertexBufCmd, DrawCmd, FrameBuilder, SetViewportCmd};
    use aqueduct_gpu::opcodes::FrameOp;
    use aqueduct_gpu::{
        Tier2DepthState, VertexAttributeDesc, VertexBindingDesc,
        VertexFormat, VertexInputState,
    };
    use aqueduct_gpu::{Tier2CompareOp, Tier2StencilOp, Tier2StencilOpState, Tier2StencilState};
    let stencil = |compare_op, pass_op, reference| {
        let face = Tier2StencilOpState {
            compare_op, pass_op, reference, compare_mask: 0xFF, write_mask: 0xFF, ..Default::default()
        };
        Some(Tier2StencilState { test_enable: true, front: face, back: face })
    };
    for (derivative, demote, stencilled) in
        [(false, false, false), (true, false, false), (false, true, false), (true, true, false), (false, false, true)]
    {
        let case = format!("derivative {derivative}, demote {demote}, stencil {stencilled}");
        let (_cache, registry) = tier2_registry();
        let vs_id = registry.register(&build_passthrough_vs_d5()).expect("vs");
        let fs_cut = registry.register(&build_discard_odd_columns_fs(derivative, demote)).expect("fs");
        let fs_blue = registry.register(&build_constant_color_spirv([0.0, 0.0, 1.0, 1.0])).unwrap();
        let backend = Tier2Backend::new(registry);
        let image_id = ResourceId::new(IdNamespace::IcdRuntime, 0xF801);
        let (pipe_cut, pipe_blue) = (ResourceId::new(IdNamespace::IcdRuntime, 0xF802),
                                     ResourceId::new(IdNamespace::IcdRuntime, 0xF803));
        let (vbuf_near, vbuf_far) = (ResourceId::new(IdNamespace::IcdRuntime, 0xF804),
                                     ResourceId::new(IdNamespace::IcdRuntime, 0xF805));
        backend.image_created(image_id, 8, 8);
        let layout = VertexInputState {
            bindings: vec![VertexBindingDesc { binding: 0, stride: 12, per_instance: false }],
            attributes: vec![VertexAttributeDesc {
                location: 0, binding: 0, format: VertexFormat::R32g32b32Sfloat, offset: 0,
            }],
        };
        let depth_on = Some(Tier2DepthState { test_enable: true, write_enable: true, ..Default::default() });
        let (cut_stencil, blue_stencil, blue_depth) = if stencilled {
            (stencil(Tier2CompareOp::Always, Tier2StencilOp::Replace, 1),
             stencil(Tier2CompareOp::Equal, Tier2StencilOp::Keep, 0), None)
        } else {
            (None, None, depth_on)
        };
        for (pipe, fs, depth, st) in [(pipe_cut, fs_cut, depth_on, cut_stencil), (pipe_blue, fs_blue, blue_depth, blue_stencil)] {
            backend.bind_pipeline_vs(pipe, vs_id);
            backend.bind_pipeline(pipe, fs);
            backend.bind_layout(pipe, layout.clone());
            backend.bind_raster_state(pipe, depth, None, &[], None, Default::default(), st, false);
        }
        // A triangle over the whole target at depth z.
        let tri = |z: f32| -> Vec<u8> {
            [[-1.0f32, -1.0, z], [3.0, -1.0, z], [-1.0, 3.0, z]]
                .iter().flatten().flat_map(|f| f.to_le_bytes()).collect()
        };
        for (id, z) in [(vbuf_near, 0.3), (vbuf_far, 0.7)] {
            backend.buffer_created(id, 36);
            backend.buffer_write_bytes(id, 0, &tri(z)).unwrap();
        }
        let mut fb = FrameBuilder::new(8192);
        let mut begin = [0u8; 12];
        begin[..4].copy_from_slice(&image_id.raw().to_le_bytes());
        fb.push(FrameOp::BeginRenderPass, &begin).unwrap();
        fb.push_set_viewport(SetViewportCmd {
            x: 0.0, y: 0.0, width: 8.0, height: 8.0, min_depth: 0.0, max_depth: 1.0,
        }).unwrap();
        for (pipe, vbuf) in [(pipe_cut, vbuf_near), (pipe_blue, vbuf_far)] {
            fb.push(FrameOp::BindPipeline, &pipe.raw().to_le_bytes()).unwrap();
            fb.push_bind_vertex_buf(BindVertexBufCmd { binding: 0, buffer_id: vbuf.raw(), offset: 0 }).unwrap();
            fb.push_draw(DrawCmd { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }).unwrap();
        }
        fb.push(FrameOp::EndRenderPass, &[]).unwrap();
        backend.submit_frame(ResourceId::new(IdNamespace::IcdRuntime, 0xF806), 1, fb.as_bytes());

        assert_eq!(backend.draw_count(), 2, "{case}: a draw was skipped");
        let px = backend.read_image_pixels(image_id).unwrap();
        for y in 0..8 {
            for x in 0..8 {
                let i = (y * 8 + x) * 4;
                let want = if x % 2 == 1 { [0, 0, 255, 255] } else { [0, 255, 0, 255] };
                assert_eq!(&px[i..i + 4], &want, "{case}: ({x},{y})");
            }
        }
    }
}
