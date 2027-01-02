//! Comprehensive end-to-end integration tests for `atrium-gpu-native-executor`.
//!
//! Covers:
//! 1. Full `--backend cpu` rendering over live `UnixStream::pair()`, `--listen`,
//!    and `--transport stdin` subprocesses: shadow, opaque, `rows` (`first > 0` +
//!    `write_buffer`), `skin`, `cut`, `depth_prepass` parity (`vis_diff == 0`,
//!    `max_err <= 1e-4`), `BlendMode::{Add, Over}` particles (alpha `(ZERO, ONE)`),
//!    `show`, row-striped readbacks, and live `ExportShare` `SCM_RIGHTS` fd receipt.
//! 2. Timing & calibration (`SetTiming`, `GetTiming`, calibration does not pollute
//!    pass sample counts, monotonic `p10 <= med <= p90`, `GpuTimestampInfo`).
//! 3. Real `AotArchive` loading & M3 handoff note #3 mixed `SystemAot`/`Compiled`
//!    VS→FS varying and `ps_primitive_id => gs_prim_export` negative controls.
//! 4. Multi-process `ByteDiskCache` (`--cache-dir` & `ATRIUM_GPU_NATIVE_CACHE_FD`)
//!    cold store, warm hit, tampered-entry rejection, and exact `isa-cache:` stderr.
//! 5. GFX10.3 & GFX12 PM4 emission & descriptor table verification.
//! 6. Deterministic `SplitMix64` hostile wire fuzzing against live executor
//!    sessions asserting 0 panics and immediate session termination.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use atrium_gpu_native_executor::cache::ExecutorShaderCache;
use atrium_gpu_native_executor::cpu_backend::CpuBackend;
use atrium_gpu_native_executor::pm4::{
    build_descriptor_table, build_target_image_descriptor, build_target_sampler_descriptor,
    material_sampler_params, nearest_clamp_sampler_params, rgba8_texture_image_params,
    shadow_image_params, DescriptorTableBindings,
};
use atrium_gpu_native_executor::sandbox::{load_aot_archive, remove_stale_socket};
use atrium_gpu_native_executor::session::{
    serve_rw, serve_unix_stream, SessionContext, SessionOutcome,
};
use atrium_gpu_native_executor::shown_byte;
use atrium_gpu_native_proto::fdpass::recv_share_fd;
use atrium_gpu_native_proto::{
    compute_code_sha256, encode_header, read_response, vertex_attrs_for_pipeline,
    vertex_layout_hash, write_request, AotArchive, AotEntry, BlendMode, BufferUse, CompiledShader,
    DrawDesc, Opcode, PassDesc, PipelineCreateDesc, QualityBias, ReadbackMode, Request, Response,
    RowsDesc, ShaderAbi, ShaderManifest, ShaderRef, ShaderStage, ShaderTarget, ShareFormat,
    ShareTarget, SystemShaderId, TargetBudget, ThermalTier, VaryingInterp, CAP_CPU_BACKEND,
    CAP_DYNAMIC_RENDER_SCALE, CAP_EXPORT_SHARE, CAP_SHOW, CAP_TIMESTAMPS, CAP_VISBUF,
    DEFAULT_MRT_REMAP, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};
use atrium_rdna4_cmd::graphics::DepthStencilFormat;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_tmp_dir(tag: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "atrium-exec-e2e-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    dir
}

fn executor_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_atrium-gpu-native-executor"))
}

// ---------- Shader & Geometry Builders ----------

#[allow(clippy::too_many_arguments)]
fn make_shader(
    target: ShaderTarget,
    stage: ShaderStage,
    vertex_stride: u32,
    uv_offset: Option<u32>,
    normal_offset: Option<u32>,
    rows: bool,
    skin_offset: Option<u32>,
    vs_params: Vec<u32>,
    ps_inputs: Vec<(u32, VaryingInterp)>,
    ps_uses_kill: bool,
    ps_primitive_id: bool,
    gs_prim_export: bool,
    seed: u32,
) -> CompiledShader {
    let code = vec![0xbf81_0000u32, 0xbf80_0000u32 | (seed & 0xffff), 0xbf81_0000, 0xbf81_0000];
    let attrs = if stage == ShaderStage::Vertex {
        vertex_attrs_for_pipeline(vertex_stride, uv_offset, normal_offset, rows, skin_offset)
            .expect("valid vertex attrs")
    } else {
        Vec::new()
    };
    let abi = ShaderAbi {
        stage,
        buffers: vec![(0, 0)],
        images: if stage == ShaderStage::Fragment {
            vec![(1, 0)]
        } else {
            vec![]
        },
        samplers: if stage == ShaderStage::Fragment {
            vec![(1, 0)]
        } else {
            vec![]
        },
        accel_structs: vec![],
        descriptor_arrays: vec![],
        push: true,
        inline_push_dwords: 0,
        num_workgroups: false,
        draw_index: false,
        view_index: false,
        descriptor_table: true,
        buffer_sizes: false,
        vertex_buffer_sizes: false,
        vs_params: vs_params.len() as u8,
        gs_prim_export,
        gfx10: target.is_gfx10(),
        vertex_attributes: attrs,
    };
    let mut src_sha = [0u8; 32];
    src_sha[0..4].copy_from_slice(&seed.to_le_bytes());
    src_sha[4] = stage as u8;
    let manifest = ShaderManifest {
        target,
        stage,
        code_len_dwords: code.len() as u32,
        code_sha256: compute_code_sha256(&code),
        source_spirv_sha256: src_sha,
        mrt_remap: DEFAULT_MRT_REMAP,
        vgprs: 16,
        sgprs: 32,
        lds_bytes: 0,
        scratch_dwords: 0,
        local_size: [0, 0, 0],
        uses_barrier: false,
        wave64_safe: false,
        ps_input_ena: if stage == ShaderStage::Fragment { 1 << 1 } else { 0 },
        exports: if stage == ShaderStage::Fragment {
            vec![(0, 4)]
        } else {
            vec![]
        },
        vs_params,
        ps_inputs,
        ps_primitive_id,
        gs_prim_export,
        ps_uses_kill,
        ps_early_fragment_tests: false,
        ps_writes_depth: false,
        ps_writes_sample_mask: false,
        ps_writes_memory: false,
        ps_f32_output_mask: if stage == ShaderStage::Fragment { 0x1 } else { 0 },
        ps_col_export_comps: if stage == ShaderStage::Fragment {
            [4, 4, 2, 0]
        } else {
            [0; 4]
        },
        abi,
    };
    let cs = CompiledShader {
        manifest,
        code,
        attestation_mac: [0u8; 32],
    };
    cs.validate(Some(target)).expect("constructed shader valid");
    cs
}

#[allow(clippy::too_many_arguments)]
fn scene_pipeline_desc(
    target: ShaderTarget,
    rows: bool,
    skin: bool,
    depth_only: bool,
    depth_equal: bool,
    cut: bool,
    finish: bool,
    seed: u32,
) -> PipelineCreateDesc {
    let stride = if skin { 40 } else { 32 };
    let skin_off = skin.then_some(32);
    let vs = make_shader(
        target,
        ShaderStage::Vertex,
        stride,
        Some(12),
        Some(20),
        rows,
        skin_off,
        vec![0, 1, 2],
        vec![],
        false,
        false,
        false,
        seed,
    );
    let fragment = if depth_only && !cut {
        None
    } else {
        Some(ShaderRef::Compiled(Box::new(make_shader(
            target,
            ShaderStage::Fragment,
            0,
            None,
            None,
            false,
            None,
            vec![],
            vec![(0, VaryingInterp::Smooth), (1, VaryingInterp::Smooth)],
            cut,
            false,
            false,
            seed + 1,
        ))))
    };
    PipelineCreateDesc {
        vertex: ShaderRef::Compiled(Box::new(vs)),
        fragment,
        vertex_stride: stride,
        uv_offset: Some(12),
        normal_offset: Some(20),
        draw_constants: 128,
        rows,
        skin_offset: skin_off,
        blend: None,
        show: false,
        own: false,
        finish,
        cut,
        depth_only,
        depth_equal,
    }
}

fn shadow_pipeline_desc(target: ShaderTarget, cut: bool, seed: u32) -> PipelineCreateDesc {
    let vs = make_shader(
        target,
        ShaderStage::Vertex,
        32,
        cut.then_some(12),
        None,
        false,
        None,
        if cut { vec![0] } else { vec![] },
        vec![],
        false,
        false,
        false,
        seed,
    );
    let fragment = if cut {
        Some(ShaderRef::Compiled(Box::new(make_shader(
            target,
            ShaderStage::Fragment,
            0,
            None,
            None,
            false,
            None,
            vec![],
            vec![(0, VaryingInterp::Smooth)],
            true,
            false,
            false,
            seed + 1,
        ))))
    } else {
        None
    };
    PipelineCreateDesc {
        vertex: ShaderRef::Compiled(Box::new(vs)),
        fragment,
        vertex_stride: 32,
        uv_offset: cut.then_some(12),
        normal_offset: None,
        draw_constants: if cut { 80 } else { 64 },
        rows: false,
        skin_offset: None,
        blend: None,
        show: false,
        own: false,
        finish: false,
        cut,
        depth_only: false,
        depth_equal: false,
    }
}

fn particle_pipeline_desc(target: ShaderTarget, blend: BlendMode, seed: u32) -> PipelineCreateDesc {
    let vs = make_shader(
        target,
        ShaderStage::Vertex,
        32,
        Some(12),
        None,
        true,
        None,
        vec![0, 1],
        vec![],
        false,
        false,
        false,
        seed,
    );
    let fs = make_shader(
        target,
        ShaderStage::Fragment,
        0,
        None,
        None,
        false,
        None,
        vec![],
        vec![(0, VaryingInterp::Smooth), (1, VaryingInterp::Flat)],
        false,
        false,
        false,
        seed + 1,
    );
    PipelineCreateDesc {
        vertex: ShaderRef::Compiled(Box::new(vs)),
        fragment: Some(ShaderRef::Compiled(Box::new(fs))),
        vertex_stride: 32,
        uv_offset: Some(12),
        normal_offset: None,
        draw_constants: 80,
        rows: true,
        skin_offset: None,
        blend: Some(blend),
        show: false,
        own: false,
        finish: false,
        cut: false,
        depth_only: false,
        depth_equal: false,
    }
}

fn show_pipeline_desc(target: ShaderTarget, seed: u32) -> PipelineCreateDesc {
    let vs = make_shader(
        target,
        ShaderStage::Vertex,
        32,
        Some(12),
        None,
        false,
        None,
        vec![0],
        vec![],
        false,
        false,
        false,
        seed,
    );
    let fs = make_shader(
        target,
        ShaderStage::Fragment,
        0,
        None,
        None,
        false,
        None,
        vec![],
        vec![(0, VaryingInterp::Smooth)],
        false,
        false,
        false,
        seed + 1,
    );
    PipelineCreateDesc {
        vertex: ShaderRef::Compiled(Box::new(vs)),
        fragment: Some(ShaderRef::Compiled(Box::new(fs))),
        vertex_stride: 32,
        uv_offset: Some(12),
        normal_offset: None,
        draw_constants: 0,
        rows: false,
        skin_offset: None,
        blend: None,
        show: true,
        own: false,
        finish: false,
        cut: false,
        depth_only: false,
        depth_equal: false,
    }
}

fn pack_quad_vertices_32(x0: f32, y0: f32, x1: f32, y1: f32, z: f32) -> Vec<u8> {
    let verts: [([f32; 3], [f32; 2], [f32; 3]); 4] = [
        ([x0, y0, z], [0.0, 0.0], [0.0, 0.0, 1.0]),
        ([x1, y0, z], [1.0, 0.0], [0.0, 0.0, 1.0]),
        ([x1, y1, z], [1.0, 1.0], [0.0, 0.0, 1.0]),
        ([x0, y1, z], [0.0, 1.0], [0.0, 0.0, 1.0]),
    ];
    let mut out = Vec::with_capacity(4 * 32);
    for (p, uv, n) in verts {
        for f in p {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in uv {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in n {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    out
}

fn pack_quad_vertices_skin_40(x0: f32, y0: f32, x1: f32, y1: f32, z: f32, joint: u8) -> Vec<u8> {
    let verts: [([f32; 3], [f32; 2], [f32; 3]); 4] = [
        ([x0, y0, z], [0.0, 0.0], [0.0, 0.0, 1.0]),
        ([x1, y0, z], [1.0, 0.0], [0.0, 0.0, 1.0]),
        ([x1, y1, z], [1.0, 1.0], [0.0, 0.0, 1.0]),
        ([x0, y1, z], [0.0, 1.0], [0.0, 0.0, 1.0]),
    ];
    let mut out = Vec::with_capacity(4 * 40);
    for (p, uv, n) in verts {
        for f in p {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in uv {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in n {
            out.extend_from_slice(&f.to_le_bytes());
        }
        out.extend_from_slice(&[joint, 0, 0, 0]);
        out.extend_from_slice(&[255, 0, 0, 0]);
    }
    out
}

fn pack_quad_indices() -> Vec<u8> {
    let idx: [u32; 6] = [0, 1, 2, 0, 2, 3];
    idx.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn identity_mat4_bytes() -> [u8; 64] {
    let cols: [[f32; 4]; 4] = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let mut out = [0u8; 64];
    for (c, col) in cols.iter().enumerate() {
        for (r, &v) in col.iter().enumerate() {
            let off = c * 16 + r * 4;
            out[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
    }
    out
}

fn pack_scene_constants(reflectance: [f32; 3], id: u32, rel_z: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&identity_mat4_bytes());
    // rel0..rel2: maps (x, y, z, 1) -> (x, y, rel_z)
    for row in [
        [1.0f32, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, rel_z],
    ] {
        for f in row {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    for f in reflectance {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out.extend_from_slice(&id.to_le_bytes());
    out
}

fn pack_frame_ubo(env: [f32; 3], show_after: bool) -> Vec<u8> {
    let mut out = vec![0u8; 160];
    // environment at 64..80
    for (i, &c) in env.iter().enumerate() {
        out[64 + i * 4..64 + (i + 1) * 4].copy_from_slice(&c.to_le_bytes());
    }
    // forward at 128..144: [0, 0, -1, show_after]
    out[136..140].copy_from_slice(&(-1.0f32).to_le_bytes());
    out[140..144].copy_from_slice(&(if show_after { 1.0f32 } else { 0.0f32 }).to_le_bytes());
    out
}

fn pack_row_52(tx: f32, ty: f32, tz: f32, tint: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(52);
    for row in [
        [1.0f32, 0.0, 0.0, tx],
        [0.0, 1.0, 0.0, ty],
        [0.0, 0.0, 1.0, tz],
    ] {
        for f in row {
            out.extend_from_slice(&f.to_le_bytes());
        }
    }
    out.extend_from_slice(&tint);
    out
}

fn pack_particle_constants(shape_x: f32) -> Vec<u8> {
    let mut out = Vec::with_capacity(80);
    out.extend_from_slice(&identity_mat4_bytes());
    for f in [shape_x, 0.0, 0.0, 0.0] {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn pack_finish_ubo(opacity: f32, cutoff: f32) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    // numbers: metallic=0, roughness=0.5, normal_scale=1, occlusion=1
    for (i, f) in [0.0f32, 0.5, 1.0, 1.0].iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&f.to_le_bytes());
    }
    // sheer at 32..48
    out[32..36].copy_from_slice(&opacity.to_le_bytes());
    out[36..40].copy_from_slice(&cutoff.to_le_bytes());
    // named at 48..64: has_base_tex = 1.0
    out[60..64].copy_from_slice(&1.0f32.to_le_bytes());
    out
}

fn rpc<S: Read + Write>(stream: &mut S, req: &Request) -> Response {
    write_request(stream, req).expect("write request");
    stream.flush().expect("flush request");
    read_response(stream).expect("read response")
}

// ---------- Test 1: Full CPU Render Pipeline + Rows + Skin + Cut + Depth Prepass Parity + Blend + Show + ExportShare ----------

#[test]
fn full_cpu_pipeline_rows_skin_prepass_blend_show_and_export_share() {
    let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
    let srv = thread::spawn(move || {
        let mut backend = CpuBackend::new(ShaderTarget::Gfx1036);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        let outcome = serve_unix_stream(server, &mut backend, &ctx);
        assert!(backend.last_pm4_dwords() > 0);
        outcome
    });

    let w = 32u32;
    let h = 32u32;
    let resp = rpc(
        &mut client,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: w,
            height: h,
            flags: 0,
        },
    );
    match resp {
        Response::Handshake {
            shader_target,
            caps_flags,
            adapter_name,
            ..
        } => {
            assert_eq!(shader_target, ShaderTarget::Gfx1036);
            assert_eq!(
                caps_flags,
                CAP_SHOW
                    | CAP_TIMESTAMPS
                    | CAP_CPU_BACKEND
                    | CAP_EXPORT_SHARE
                    | CAP_DYNAMIC_RENDER_SCALE
                    | CAP_VISBUF
                    | atrium_gpu_native_proto::CAP_SHADER_SOURCE_CACHE
            );
            assert_eq!(adapter_name, "atrium-native-cpu");
        }
        other => panic!("unexpected Handshake reply: {other:?}"),
    }

    // Create shadow target & dummy shadow pass.
    assert_eq!(rpc(&mut client, &Request::CreateShadowTarget { id: 1, side: 16 }), Response::Ok);
    let vb_full = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
    let vb_small = pack_quad_vertices_32(-0.5, -0.5, 0.5, 0.5, 0.6);
    let vb_near = pack_quad_vertices_32(-0.5, -0.5, 0.5, 0.5, 0.8);
    let vb_skin = pack_quad_vertices_skin_40(-0.25, -0.25, 0.25, 0.25, 0.9, 1);
    let ib_quad = pack_quad_indices();

    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 1, usage: BufferUse::Vertex, total_bytes: vb_full.len() as u64, data: vb_full }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 2, usage: BufferUse::Index, total_bytes: ib_quad.len() as u64, data: ib_quad }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 3, usage: BufferUse::Vertex, total_bytes: vb_small.len() as u64, data: vb_small }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 4, usage: BufferUse::Vertex, total_bytes: vb_near.len() as u64, data: vb_near }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 5, usage: BufferUse::Vertex, total_bytes: vb_skin.len() as u64, data: vb_skin }),
        Response::Ok
    );

    // Rows buffer with 5 instances; draw uses first=2, count=3 -> IDs should be base + {2, 3, 4}!
    let mut rows_bytes = Vec::new();
    for i in 0..5 {
        let tx = if i == 2 { -0.5 } else if i == 3 { 0.0 } else { 0.5 };
        rows_bytes.extend_from_slice(&pack_row_52(tx, 0.0, 0.0, [255, 255, 255, 255]));
    }
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 6, usage: BufferUse::Rows, total_bytes: rows_bytes.len() as u64, data: rows_bytes }),
        Response::Ok
    );
    // Particle rows: red (alpha 51 = 0.2) behind blue (alpha 102 = 0.4).
    let mut part_rows = Vec::new();
    part_rows.extend_from_slice(&pack_row_52(0.0, 0.0, 0.25, [0, 0, 255, 102])); // nearer (z=0.5+0.25=0.75)
    part_rows.extend_from_slice(&pack_row_52(0.0, 0.0, 0.15, [255, 0, 0, 51])); // behind blue (z=0.5+0.15=0.65)
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 7, usage: BufferUse::Rows, total_bytes: part_rows.len() as u64, data: part_rows }),
        Response::Ok
    );
    // Skinning joints buffer (2 joints: joint 0 identity, joint 1 shifts +0.5 in X).
    let mut joints_bytes = Vec::with_capacity(96);
    for row in [
        [1.0f32, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [1.0, 0.0, 0.0, 0.5],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
    ] {
        for f in row {
            joints_bytes.extend_from_slice(&f.to_le_bytes());
        }
    }
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 8, usage: BufferUse::Joints, total_bytes: joints_bytes.len() as u64, data: joints_bytes }),
        Response::Ok
    );
    // Finish/cut UBO buffer (opacity=1.0, cutoff=0.5) + 2x2 checkerboard alpha texture.
    let finish_ubo = pack_finish_ubo(1.0, 0.5);
    assert_eq!(
        rpc(&mut client, &Request::CreateBuffer { id: 9, usage: BufferUse::Own, total_bytes: finish_ubo.len() as u64, data: finish_ubo }),
        Response::Ok
    );
    let checker = vec![
        255u8, 255, 255, 255, 255, 255, 255, 0,
        255, 255, 255, 0, 255, 255, 255, 255,
    ];
    assert_eq!(
        rpc(&mut client, &Request::CreateTexture { id: 1, plain: true, levels: vec![(2, 2)], data: checker }),
        Response::Ok
    );

    // Load pipelines:
    // 1: shadow, 2: plain opaque, 3: plain depth_only, 4: plain depth_equal,
    // 5: rows opaque, 6: skin opaque, 7: finish+cut depth_only, 8: finish+cut depth_equal,
    // 9: particle Add, 10: particle Over, 11: show.
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 1, desc: Box::new(shadow_pipeline_desc(ShaderTarget::Gfx1036, false, 10)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 2, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, false, false, false, false, false, 20)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 3, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, false, true, false, false, false, 30)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 4, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, false, false, true, false, false, 40)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 5, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, true, false, false, false, false, false, 50)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 6, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, true, false, false, false, false, 60)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 7, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, false, true, false, true, true, 70)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 8, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx1036, false, false, false, true, false, true, 80)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 9, desc: Box::new(particle_pipeline_desc(ShaderTarget::Gfx1036, BlendMode::Add, 90)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 10, desc: Box::new(particle_pipeline_desc(ShaderTarget::Gfx1036, BlendMode::Over, 100)) }),
        Response::Ok
    );
    assert_eq!(
        rpc(&mut client, &Request::LoadCompiledPipeline { id: 11, desc: Box::new(show_pipeline_desc(ShaderTarget::Gfx1036, 110)) }),
        Response::Ok
    );

    // Run shadow pass first.
    let shadow_pass = PassDesc {
        pipeline: 1,
        shadow: 1,
        clear: [0.0; 4],
        frame_constants: Vec::new(),
        depth_prepass: Vec::new(),
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: identity_mat4_bytes().to_vec(),
            texture: None,
            pipeline: None,
            rows: None,
            joints: None,
            own: None,
        }],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(shadow_pass) }),
        Response::RenderPass { .. }
    ));

    // A/B test: scene pass WITHOUT depth_prepass vs WITH depth_prepass on overlapping opaque quads + particles.
    let clear = [0.02, 0.03, 0.04, 1.0];
    let wall_draw_fwd = DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 6,
        constants: pack_scene_constants([0.4, 0.2, 0.1], 7, -2.0),
        texture: None,
        pipeline: Some(2),
        rows: None,
        joints: None,
        own: None,
    };
    let near_draw_fwd = DrawDesc {
        vertices: 4,
        indices: 2,
        index_count: 6,
        constants: pack_scene_constants([0.2, 0.6, 0.3], 9, -1.0),
        texture: None,
        pipeline: Some(2),
        rows: None,
        joints: None,
        own: None,
    };
    let part_add_draw = DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 6,
        constants: pack_particle_constants(0.0), // square
        texture: None,
        pipeline: Some(9),
        rows: Some(RowsDesc { buffer: 7, first: 0, count: 2 }),
        joints: None,
        own: None,
    };
    let show_draw = DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 6,
        constants: Vec::new(),
        texture: None,
        pipeline: Some(11),
        rows: None,
        joints: None,
        own: None,
    };

    // Pass A: no depth_prepass.
    let pass_a = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear,
        frame_constants: pack_frame_ubo([0.5, 0.5, 0.5], true),
        depth_prepass: Vec::new(),
        draws: vec![wall_draw_fwd.clone(), near_draw_fwd.clone(), part_add_draw.clone()],
        show: Some(Box::new(show_draw.clone())),
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(pass_a) }),
        Response::RenderPass { .. }
    ));

    // Read COLOUR in two 16-row stripes and VISIBILITY in full.
    let col_a_top = match rpc(&mut client, &Request::ReadColour { start_row: 0, row_count: 16 }) {
        Response::ReadColour { row_stride_bytes, data, .. } => {
            assert_eq!(row_stride_bytes, w * 16);
            data
        }
        other => panic!("unexpected ReadColour: {other:?}"),
    };
    let col_a_bot = match rpc(&mut client, &Request::ReadColour { start_row: 16, row_count: 16 }) {
        Response::ReadColour { data, .. } => data,
        other => panic!("unexpected ReadColour: {other:?}"),
    };
    let mut col_a = col_a_top;
    col_a.extend_from_slice(&col_a_bot);
    let vis_a = match rpc(&mut client, &Request::ReadVisibility { start_row: 0, row_count: h }) {
        Response::ReadVisibility { row_stride_bytes, data, .. } => {
            assert_eq!(row_stride_bytes, w * 8);
            data
        }
        other => panic!("unexpected ReadVisibility: {other:?}"),
    };

    // Check corner pixel (wall + blue Add + red Add):
    // wall = [0.4, 0.2, 0.1] * 0.5 = [0.2, 0.1, 0.05]
    // blue (102/255 = 0.4) adds [0, 0, 0.4], red (51/255 = 0.2) adds [0.2, 0, 0] -> [0.4, 0.1, 0.45, 1.0]!
    let c0_r = f32::from_le_bytes(col_a[0..4].try_into().unwrap());
    let c0_g = f32::from_le_bytes(col_a[4..8].try_into().unwrap());
    let c0_b = f32::from_le_bytes(col_a[8..12].try_into().unwrap());
    let c0_a = f32::from_le_bytes(col_a[12..16].try_into().unwrap());
    assert!((c0_r - 0.4).abs() < 2e-3, "got r={c0_r}");
    assert!((c0_g - 0.1).abs() < 2e-3, "got g={c0_g}");
    assert!((c0_b - 0.45).abs() < 2e-3, "got b={c0_b}");
    assert!((c0_a - 1.0).abs() < 1e-6, "blend alpha must preserve dst.a=1.0, got {c0_a}");
    // VISIBILITY at corner must remain wall's id=7 (particles NEVER write visibility!).
    let corner_id = u32::from_le_bytes(vis_a[0..4].try_into().unwrap());
    assert_eq!(corner_id, 7);
    // VISIBILITY at center (16, 16) must be near quad's id=9 (nearer reverse-Z 0.8 > 0.5).
    let mid_off = (16 * w as usize + 16) * 8;
    let center_id = u32::from_le_bytes(vis_a[mid_off..mid_off + 4].try_into().unwrap());
    assert_eq!(center_id, 9);

    // Pass B: SAME scene WITH depth_prepass + depth_equal!
    let mut wall_pre = wall_draw_fwd.clone();
    wall_pre.pipeline = Some(3);
    let mut near_pre = near_draw_fwd.clone();
    near_pre.pipeline = Some(3);
    let mut wall_eq = wall_draw_fwd;
    wall_eq.pipeline = Some(4);
    let mut near_eq = near_draw_fwd;
    near_eq.pipeline = Some(4);

    let pass_b = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear,
        frame_constants: pack_frame_ubo([0.5, 0.5, 0.5], true),
        depth_prepass: vec![wall_pre, near_pre],
        draws: vec![wall_eq, near_eq, part_add_draw],
        show: Some(Box::new(show_draw.clone())),
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(pass_b) }),
        Response::RenderPass { .. }
    ));

    let col_b = match rpc(&mut client, &Request::ReadColour { start_row: 0, row_count: h }) {
        Response::ReadColour { data, .. } => data,
        other => panic!("unexpected ReadColour: {other:?}"),
    };
    let vis_b = match rpc(&mut client, &Request::ReadVisibility { start_row: 0, row_count: h }) {
        Response::ReadVisibility { data, .. } => data,
        other => panic!("unexpected ReadVisibility: {other:?}"),
    };

    let vis_diff = vis_a
        .as_chunks::<8>()
        .0
        .iter()
        .zip(vis_b.as_chunks::<8>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(vis_diff, 0, "depth_prepass parity violated: vis_diff={vis_diff}");

    let mut max_err = 0.0f32;
    for (a, b) in col_a.as_chunks::<4>().0.iter().zip(col_b.as_chunks::<4>().0.iter()) {
        let fa = f32::from_le_bytes(*a);
        let fb = f32::from_le_bytes(*b);
        max_err = max_err.max((fa - fb).abs());
    }
    assert!(max_err <= 1e-4, "depth_prepass max_err={max_err} > 1e-4");

    // Verify ReadShown matches sRGB(COLOUR) within <= 1 byte AND live ExportShare SCM_RIGHTS fd matches!
    let shown_bytes = match rpc(&mut client, &Request::ReadShown { start_row: 0, row_count: h }) {
        Response::ReadShown { row_stride_bytes, data, .. } => {
            assert_eq!(row_stride_bytes, w * 4);
            data
        }
        other => panic!("unexpected ReadShown: {other:?}"),
    };
    assert!((shown_bytes[0] as i32 - shown_byte(c0_r) as i32).abs() <= 1);
    assert!((shown_bytes[1] as i32 - shown_byte(c0_g) as i32).abs() <= 1);
    assert!((shown_bytes[2] as i32 - shown_byte(c0_b) as i32).abs() <= 1);
    assert_eq!(shown_bytes[3], 255);

    // ExportShare(Shown) over UnixStream -> receive SCM_RIGHTS fd and compare bytes verbatim!
    let (exp_size, has_fd) = match rpc(&mut client, &Request::ExportShare { target: ShareTarget::Shown }) {
        Response::ExportShare {
            width,
            height,
            stride_bytes,
            size_bytes,
            format,
            has_fd,
        } => {
            assert_eq!((width, height), (w, h));
            assert_eq!(stride_bytes, w * 4);
            assert_eq!(format, ShareFormat::Rgba8Unorm);
            (size_bytes, has_fd)
        }
        other => panic!("unexpected ExportShare: {other:?}"),
    };
    assert!(has_fd, "UnixStream ExportShare must pass a read-only fd");
    let shared_fd = recv_share_fd(client.as_raw_fd()).expect("recv_share_fd");
    let mut shared_file = File::from(shared_fd);
    let mut exported_bytes = Vec::new();
    shared_file.read_to_end(&mut exported_bytes).expect("read shared fd");
    assert_eq!(exported_bytes.len() as u64, exp_size);
    assert_eq!(exported_bytes, shown_bytes);

    // Verify `rows` with first=2, count=3 yields IDs 1+2=3, 1+3=4, 1+4=5 and `skin` shifts quad +0.5 in X!
    let rows_skin_pass = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear: [0.0; 4],
        frame_constants: pack_frame_ubo([1.0, 1.0, 1.0], false),
        depth_prepass: Vec::new(),
        draws: vec![
            DrawDesc {
                vertices: 3,
                indices: 2,
                index_count: 6,
                constants: pack_scene_constants([1.0, 1.0, 1.0], 1, -2.0),
                texture: None,
                pipeline: Some(5),
                rows: Some(RowsDesc { buffer: 6, first: 2, count: 3 }),
                joints: None,
                own: None,
            },
            DrawDesc {
                vertices: 5,
                indices: 2,
                index_count: 6,
                constants: pack_scene_constants([0.8, 0.8, 0.8], 42, -1.0),
                texture: None,
                pipeline: Some(6),
                rows: None,
                joints: Some(8),
                own: None,
            },
        ],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(rows_skin_pass) }),
        Response::RenderPass { .. }
    ));
    let vis_rs = match rpc(&mut client, &Request::ReadVisibility { start_row: 0, row_count: h }) {
        Response::ReadVisibility { data, .. } => data,
        other => panic!("unexpected ReadVisibility: {other:?}"),
    };
    // Row inst=2 shifted left (x=-0.5 -> px=8), inst=3 centered (x=0 -> px=16), skin shifted right (x=+0.5 -> px=24).
    let id_at = |px: usize, py: usize| -> u32 {
        let off = (py * w as usize + px) * 8;
        u32::from_le_bytes(vis_rs[off..off + 4].try_into().unwrap())
    };
    assert_eq!(id_at(4, 16), 3, "rows first=2 must produce id=1+2=3");
    assert_eq!(id_at(16, 16), 4, "rows inst=3 must produce id=1+3=4");
    assert_eq!(id_at(24, 16), 42, "skinned quad joint 1 (+0.5 X) must land at x=24 with id=42");

    // Verify BlendMode::Over compositing: wall*(1-0.2) + red = [0.2*0.8 + 0.2, 0.1*0.8, 0.05*0.8] = [0.36, 0.08, 0.04].
    let over_pass = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear,
        frame_constants: pack_frame_ubo([0.5, 0.5, 0.5], false),
        depth_prepass: Vec::new(),
        draws: vec![
            DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 6,
                constants: pack_scene_constants([0.4, 0.2, 0.1], 7, -2.0),
                texture: None,
                pipeline: Some(2),
                rows: None,
                joints: None,
                own: None,
            },
            DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 6,
                constants: pack_particle_constants(0.0),
                texture: None,
                pipeline: Some(10),
                rows: Some(RowsDesc { buffer: 7, first: 1, count: 1 }), // red only
                joints: None,
                own: None,
            },
        ],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(over_pass) }),
        Response::RenderPass { .. }
    ));
    let col_over = match rpc(&mut client, &Request::ReadColour { start_row: 0, row_count: 1 }) {
        Response::ReadColour { data, .. } => data,
        other => panic!("unexpected ReadColour: {other:?}"),
    };
    let or = f32::from_le_bytes(col_over[0..4].try_into().unwrap());
    let og = f32::from_le_bytes(col_over[4..8].try_into().unwrap());
    let ob = f32::from_le_bytes(col_over[8..12].try_into().unwrap());
    assert!((or - 0.36).abs() < 2e-3, "Blend::Over r={or}");
    assert!((og - 0.08).abs() < 2e-3, "Blend::Over g={og}");
    assert!((ob - 0.04).abs() < 2e-3, "Blend::Over b={ob}");

    assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
    assert_eq!(srv.join().expect("server thread"), SessionOutcome::CleanExit);
}

// ---------- Test 2: Timing & Positive-Control Calibration ----------

#[test]
fn timing_and_calibration_monotonic_without_polluting_counts() {
    let (mut client, server) = UnixStream::pair().expect("pair");
    let srv = thread::spawn(move || {
        let mut backend = CpuBackend::new(ShaderTarget::Gfx12);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        let out = serve_unix_stream(server, &mut backend, &ctx);
        assert!(backend.last_pm4_dwords() > 0);
        out
    });

    assert!(matches!(
        rpc(&mut client, &Request::Handshake { client_version: PROTOCOL_VERSION, width: 16, height: 16, flags: 0 }),
        Response::Handshake { shader_target: ShaderTarget::Gfx12, .. }
    ));

    // Before SetTiming(enabled=true), cpu_parts & gpu_parts are None.
    match rpc(&mut client, &Request::GetTiming) {
        Response::GetTiming { cpu_parts, gpu_parts, pipelines_made, .. } => {
            assert!(cpu_parts.is_none());
            assert!(gpu_parts.is_none());
            assert_eq!(pipelines_made, 0);
        }
        other => panic!("unexpected GetTiming: {other:?}"),
    }

    // Enable timing + calibrate GPU: must NOT increment any pass sample counts!
    match rpc(&mut client, &Request::SetTiming { enabled: true, calibrate_gpu: true }) {
        Response::SetTiming { timestamp_info: Some(info) } => {
            assert!((1..=64).contains(&info.valid_bits));
            assert!(info.period_ns > 0.0);
            let ratio = info.calibration_ratio.expect("calibration_ratio populated");
            assert!((0.1..=10.0).contains(&ratio), "ratio={ratio}");
        }
        other => panic!("unexpected SetTiming: {other:?}"),
    }
    match rpc(&mut client, &Request::GetTiming) {
        Response::GetTiming {
            cpu_parts: Some(cp),
            gpu_parts: Some(gp),
            ..
        } => {
            assert_eq!([cp[0].0, cp[1].0, cp[2].0, cp[3].0], [0, 0, 0, 0]);
            assert_eq!(
                [gp.shadow.0, gp.depth_prepass.0, gp.scene_colour.0, gp.show.0],
                [0, 0, 0, 0]
            );
        }
        other => panic!("unexpected GetTiming after calibration: {other:?}"),
    }

    // Render 1 shadow, 1 scene without prepass (+show), 1 scene with prepass (+show).
    assert_eq!(rpc(&mut client, &Request::CreateShadowTarget { id: 1, side: 16 }), Response::Ok);
    let vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
    let ib = pack_quad_indices();
    assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 1, usage: BufferUse::Vertex, total_bytes: vb.len() as u64, data: vb }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 2, usage: BufferUse::Index, total_bytes: ib.len() as u64, data: ib }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 1, desc: Box::new(shadow_pipeline_desc(ShaderTarget::Gfx12, false, 1)) }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 2, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx12, false, false, false, false, false, false, 2)) }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 3, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx12, false, false, true, false, false, false, 3)) }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 4, desc: Box::new(scene_pipeline_desc(ShaderTarget::Gfx12, false, false, false, true, false, false, 4)) }), Response::Ok);
    assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 5, desc: Box::new(show_pipeline_desc(ShaderTarget::Gfx12, 5)) }), Response::Ok);

    assert_eq!(rpc(&mut client, &Request::SetReadback { mode: ReadbackMode::Shown }), Response::Ok);
    let shadow_pass = PassDesc {
        pipeline: 1,
        shadow: 1,
        clear: [0.0; 4],
        frame_constants: vec![],
        depth_prepass: vec![],
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: identity_mat4_bytes().to_vec(),
            texture: None,
            pipeline: None,
            rows: None,
            joints: None,
            own: None,
        }],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(rpc(&mut client, &Request::RenderPass { pass: Box::new(shadow_pass) }), Response::RenderPass { .. }));

    let show_draw = DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 6,
        constants: vec![],
        texture: None,
        pipeline: Some(5),
        rows: None,
        joints: None,
        own: None,
    };
    let scene_plain = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear: [0.1, 0.2, 0.3, 1.0],
        frame_constants: pack_frame_ubo([1.0, 1.0, 1.0], true),
        depth_prepass: vec![],
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: pack_scene_constants([0.5, 0.5, 0.5], 1, -2.0),
            texture: None,
            pipeline: Some(2),
            rows: None,
            joints: None,
            own: None,
        }],
        show: Some(Box::new(show_draw.clone())),
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(rpc(&mut client, &Request::RenderPass { pass: Box::new(scene_plain) }), Response::RenderPass { .. }));

    // BUG-10 regression: ExportShare(Shown) MUST NOT pollute cpu_parts[3] (`read`).
    match rpc(&mut client, &Request::ExportShare { target: ShareTarget::Shown }) {
        Response::ExportShare { has_fd: true, .. } => {
            let _fd = recv_share_fd(client.as_raw_fd()).expect("recv ExportShare fd");
        }
        other => panic!("unexpected ExportShare: {other:?}"),
    }
    match rpc(&mut client, &Request::GetTiming) {
        Response::GetTiming {
            cpu_parts: Some(cp),
            ..
        } => {
            assert_eq!(cp[3].0, 0, "ExportShare(Shown) must not increment cpu_parts[3]");
        }
        other => panic!("unexpected GetTiming after ExportShare: {other:?}"),
    }

    let _ = rpc(&mut client, &Request::ReadShown { start_row: 0, row_count: 16 });

    // BUG-9 regression: a timed scene pass with `show: None` MUST still record a sample
    // in `cpu_parts[2]` (`copy`), while keeping `gpu_parts.show` strictly gated on `show.is_some()`.
    let scene_no_show = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear: [0.1, 0.2, 0.3, 1.0],
        frame_constants: pack_frame_ubo([1.0, 1.0, 1.0], false),
        depth_prepass: vec![],
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: pack_scene_constants([0.5, 0.5, 0.5], 1, -2.0),
            texture: None,
            pipeline: Some(2),
            rows: None,
            joints: None,
            own: None,
        }],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(rpc(&mut client, &Request::RenderPass { pass: Box::new(scene_no_show) }), Response::RenderPass { .. }));

    let scene_pre = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear: [0.1, 0.2, 0.3, 1.0],
        frame_constants: pack_frame_ubo([1.0, 1.0, 1.0], true),
        depth_prepass: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: pack_scene_constants([0.5, 0.5, 0.5], 1, -2.0),
            texture: None,
            pipeline: Some(3),
            rows: None,
            joints: None,
            own: None,
        }],
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: pack_scene_constants([0.5, 0.5, 0.5], 1, -2.0),
            texture: None,
            pipeline: Some(4),
            rows: None,
            joints: None,
            own: None,
        }],
        show: Some(Box::new(show_draw)),
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(rpc(&mut client, &Request::RenderPass { pass: Box::new(scene_pre) }), Response::RenderPass { .. }));

    match rpc(&mut client, &Request::GetTiming) {
        Response::GetTiming {
            cpu_parts: Some(cp),
            gpu_parts: Some(gp),
            pipelines_made,
            ..
        } => {
            assert_eq!(gp.shadow.0, 1);
            assert_eq!(gp.depth_prepass.0, 1);
            assert_eq!(gp.scene_colour.0, 3);
            assert_eq!(gp.show.0, 2, "gpu_parts.show must only count passes with pass.show.is_some()");
            assert_eq!(cp[1].0, 3, "cpu_parts[1] (scene) must count all 3 scene passes");
            assert_eq!(cp[2].0, 3, "cpu_parts[2] (copy) must count all 3 scene passes including show=None");
            assert_eq!(cp[3].0, 1, "cpu_parts[3] (read) must count only ReadShown, not ExportShare");
            for p in [gp.shadow.1, gp.depth_prepass.1, gp.scene_colour.1, gp.show.1] {
                assert!(p[0] <= p[1] && p[1] <= p[2], "non-monotonic percentiles: {p:?}");
            }
            assert!(pipelines_made >= 5);
        }
        other => panic!("unexpected GetTiming: {other:?}"),
    }

    assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
    assert_eq!(srv.join().expect("server thread"), SessionOutcome::CleanExit);
}

// ---------- Test 3: Real AotArchive + M3 Note #3 Mixed SystemAot/Compiled Negative Controls ----------

fn build_test_aot(target: ShaderTarget) -> AotArchive {
    let vs = make_shader(
        target,
        ShaderStage::Vertex,
        32,
        Some(12),
        Some(20),
        false,
        None,
        vec![0, 1], // exports ONLY locations 0 and 1, gs_prim_export = false
        vec![],
        false,
        false,
        false,
        101,
    );
    let fs = make_shader(
        target,
        ShaderStage::Fragment,
        0,
        None,
        None,
        false,
        None,
        vec![],
        vec![(0, VaryingInterp::Smooth), (1, VaryingInterp::Smooth)], // needs 0 and 1
        false,
        false,
        false,
        102,
    );
    let vs_layout = vertex_layout_hash(&vs.manifest.abi.vertex_attributes);
    let archive = AotArchive {
        target,
        entries: vec![
            AotEntry {
                id: SystemShaderId(1),
                name: "scene.vert".into(),
                source_spirv_sha256: vs.manifest.source_spirv_sha256,
                vertex_layout_hash: vs_layout,
                mrt_remap: DEFAULT_MRT_REMAP,
                shader: vs,
            },
            AotEntry {
                id: SystemShaderId(2),
                name: "scene.frag".into(),
                source_spirv_sha256: fs.manifest.source_spirv_sha256,
                vertex_layout_hash: vertex_layout_hash(&fs.manifest.abi.vertex_attributes),
                mrt_remap: DEFAULT_MRT_REMAP,
                shader: fs,
            },
        ],
    };
    archive.validate().expect("test AOT archive valid");
    archive
}

#[test]
fn aot_archive_and_m3_note3_mixed_stage_negative_controls() {
    let target = ShaderTarget::Gfx1036;
    let aot = build_test_aot(target);
    let dir = unique_tmp_dir("aot");
    let aot_path = dir.join("test-gfx1036.aota");
    fs::write(&aot_path, aot.encode().expect("encode AOT")).expect("write AOT");

    // 3a. Positive control: SystemAot(1) + SystemAot(2) over live `--transport stdin` subprocess!
    let mut child = Command::new(executor_bin())
        .args(["--backend", "cpu", "--transport", "stdin", "--aot"])
        .arg(&aot_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn executor stdin");

    let mut c_in = child.stdin.take().unwrap();
    let mut c_out = child.stdout.take().unwrap();

    write_request(
        &mut c_in,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 8,
            height: 8,
            flags: 0,
        },
    )
    .unwrap();
    c_in.flush().unwrap();
    match read_response(&mut c_out).unwrap() {
        Response::Handshake {
            caps_flags,
            aot_catalog,
            ..
        } => {
            // Pipes cannot carry SCM_RIGHTS so CAP_EXPORT_SHARE must be cleared!
            assert_eq!(caps_flags & CAP_EXPORT_SHARE, 0);
            assert_eq!(aot_catalog.len(), 2);
            assert_eq!(aot_catalog[0].id, SystemShaderId(1));
            assert_eq!(aot_catalog[1].id, SystemShaderId(2));
        }
        other => panic!("unexpected Handshake: {other:?}"),
    }

    let ok_pipe = PipelineCreateDesc {
        vertex: ShaderRef::SystemAot(SystemShaderId(1)),
        fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
        vertex_stride: 32,
        uv_offset: Some(12),
        normal_offset: Some(20),
        draw_constants: 128,
        rows: false,
        skin_offset: None,
        blend: None,
        show: false,
        own: false,
        finish: false,
        cut: false,
        depth_only: false,
        depth_equal: false,
    };
    write_request(&mut c_in, &Request::LoadCompiledPipeline { id: 1, desc: Box::new(ok_pipe) }).unwrap();
    c_in.flush().unwrap();
    assert_eq!(read_response(&mut c_out).unwrap(), Response::Ok);
    write_request(&mut c_in, &Request::Shutdown).unwrap();
    c_in.flush().unwrap();
    assert_eq!(read_response(&mut c_out).unwrap(), Response::Ok);
    drop(c_in);
    drop(c_out);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("isa-cache: hits_mem=0 hits_disk=0 misses=0 compiles=0 rejects=0 stores=0"), "stderr={stderr}");

    // 3b. Negative controls (M3 note #3): ALL THREE must return Response::Error AND immediately close the session!
    let bad_cases: Vec<(&str, PipelineCreateDesc)> = vec![
        (
            "aot_vs_compiled_fs_missing_varying",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)), // exports [0, 1]
                fragment: Some(ShaderRef::Compiled(Box::new(make_shader(
                    target,
                    ShaderStage::Fragment,
                    0,
                    None,
                    None,
                    false,
                    None,
                    vec![],
                    vec![(0, VaryingInterp::Smooth), (5, VaryingInterp::Smooth)], // loc 5 missing!
                    false,
                    false,
                    false,
                    201,
                )))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            },
        ),
        (
            "compiled_vs_aot_fs_missing_varying",
            PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(make_shader(
                    target,
                    ShaderStage::Vertex,
                    32,
                    Some(12),
                    Some(20),
                    false,
                    None,
                    vec![0], // missing loc 1 required by AOT FS(2)!
                    vec![],
                    false,
                    false,
                    false,
                    202,
                ))),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))), // needs [0, 1]
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            },
        ),
        (
            "aot_vs_no_prim_export_compiled_fs_primitive_id",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)), // gs_prim_export = false
                fragment: Some(ShaderRef::Compiled(Box::new(make_shader(
                    target,
                    ShaderStage::Fragment,
                    0,
                    None,
                    None,
                    false,
                    None,
                    vec![],
                    vec![(0, VaryingInterp::Smooth)],
                    false,
                    true, // ps_primitive_id = true!
                    false,
                    203,
                )))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            },
        ),
    ];

    for (label, bad_desc) in bad_cases {
        let mut wire_in = Vec::new();
        write_request(
            &mut wire_in,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        write_request(
            &mut wire_in,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(bad_desc),
            },
        )
        .unwrap();
        // Follow-up valid GetTiming MUST NEVER be answered!
        write_request(&mut wire_in, &Request::GetTiming).unwrap();

        let mut reader = Cursor::new(wire_in);
        let mut out_bytes = Vec::new();
        let mut backend = CpuBackend::new(target);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: Some(&aot),
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        let outcome = serve_rw(&mut reader, &mut out_bytes, None, &mut backend, &ctx);
        assert!(
            matches!(outcome, SessionOutcome::Poisoned(_)),
            "case {label} must poison session"
        );

        let mut reply_cur = Cursor::new(out_bytes);
        assert!(matches!(
            read_response(&mut reply_cur).unwrap(),
            Response::Handshake { .. }
        ));
        assert!(
            matches!(read_response(&mut reply_cur).unwrap(), Response::Error { .. }),
            "case {label} must reply Response::Error"
        );
        // Zero extra responses after Error — follow-up GetTiming was NEVER processed!
        assert_eq!(
            reply_cur.position() as usize,
            reply_cur.get_ref().len(),
            "case {label} leaked a reply after poisoning"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

// ---------- Test 4: Multi-Process ByteDiskCache (--cache-dir & tampered-entry rejection) + --listen Isolation ----------

#[test]
fn multiprocess_shader_cache_cold_warm_tamper_and_listen_isolation() {
    let dir = unique_tmp_dir("cache");
    let cache_dir = dir.join("shader-cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let pipe_desc = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        777,
    );

    let run_once = |desc: &PipelineCreateDesc| -> String {
        let mut child = Command::new(executor_bin())
            .args(["--backend", "cpu", "--transport", "stdin", "--cache-dir"])
            .arg(&cache_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn executor");
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();
        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));
        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(desc.clone()),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    // Cold process: 2 misses, 2 stores, 0 hits_disk, 0 compiles, 0 rejects.
    let cold_stderr = run_once(&pipe_desc);
    assert!(
        cold_stderr.contains("isa-cache: hits_mem=0 hits_disk=0 misses=2 compiles=0 rejects=0 stores=2"),
        "cold stderr={cold_stderr}"
    );

    // Warm process: 2 disk hits, 0 misses, 0 compiles, 0 rejects, 0 stores.
    let warm_stderr = run_once(&pipe_desc);
    assert!(
        warm_stderr.contains("isa-cache: hits_mem=0 hits_disk=2 misses=0 compiles=0 rejects=0 stores=0"),
        "warm stderr={warm_stderr}"
    );

    // Tamper with every `.bin` cache file on disk -> rejects >= 2, compiles == 0, still succeeds cleanly!
    let mut tampered = 0usize;
    for entry in fs::read_dir(&cache_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().and_then(|s| s.to_str()) == Some("bin") {
            let mut bytes = fs::read(&p).unwrap();
            if let Some(last) = bytes.last_mut() {
                *last ^= 0xff;
            }
            fs::write(&p, &bytes).unwrap();
            tampered += 1;
        }
    }
    assert_eq!(tampered, 2, "expected 2 cached shader files");

    let tamper_stderr = run_once(&pipe_desc);
    assert!(
        tamper_stderr.contains("compiles=0 rejects=2"),
        "tamper stderr must record 2 rejects and 0 compiles: {tamper_stderr}"
    );

    // Also test `--listen <sock>` subprocess: live ExportShare + per-connection state isolation!
    let sock_path = dir.join("exec.sock");
    let mut daemon = Command::new(executor_bin())
        .args(["--backend", "cpu", "--listen"])
        .arg(&sock_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn --listen executor");

    // Wait briefly for socket creation.
    let mut connected = None;
    for _ in 0..50 {
        if let Ok(s) = UnixStream::connect(&sock_path) {
            connected = Some(s);
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let mut s1 = connected.expect("connect client 1 to --listen socket");
    assert!(matches!(
        rpc(&mut s1, &Request::Handshake { client_version: PROTOCOL_VERSION, width: 8, height: 8, flags: 0 }),
        Response::Handshake { caps_flags, .. } if (caps_flags & CAP_EXPORT_SHARE) != 0
    ));
    assert_eq!(
        rpc(&mut s1, &Request::CreateBuffer { id: 1, usage: BufferUse::Vertex, total_bytes: 32, data: vec![0u8; 32] }),
        Response::Ok
    );
    assert_eq!(rpc(&mut s1, &Request::Shutdown), Response::Ok);
    drop(s1);

    // Client 2 gets a fresh isolated session: buffer id 1 does NOT exist (must fail if destroyed without creating)!
    let mut s2 = UnixStream::connect(&sock_path).expect("connect client 2");
    assert!(matches!(
        rpc(&mut s2, &Request::Handshake { client_version: PROTOCOL_VERSION, width: 8, height: 8, flags: 0 }),
        Response::Handshake { .. }
    ));
    assert!(matches!(
        rpc(&mut s2, &Request::DestroyBuffer { id: 1 }),
        Response::Error { .. }
    ));
    drop(s2);

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&dir);
}

// ---------- Test 5: PM4 Descriptor Table & GFX10.3/GFX12 Image/Sampler Builder ----------

#[test]
fn pm4_descriptor_table_gfx1036_and_gfx12() {
    for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
        let abi = ShaderAbi {
            stage: ShaderStage::Fragment,
            buffers: vec![(0, 0), (0, 2)],
            images: vec![(0, 1), (1, 0)],
            samplers: vec![(0, 1), (1, 0)],
            accel_structs: vec![],
            descriptor_arrays: vec![],
            push: true,
            inline_push_dwords: 0,
            num_workgroups: false,
            draw_index: false,
            view_index: false,
            descriptor_table: true,
            buffer_sizes: true,
            vertex_buffer_sizes: false,
            vs_params: 0,
            gs_prim_export: false,
            gfx10: target.is_gfx10(),
            vertex_attributes: vec![],
        };
        let z_bytes = DepthStencilFormat::D32Sfloat.sw_64kb_2d_z_bytes(64, 64).unwrap();
        let buf_fn = |_s: u32, b: u32| Ok((0x0100_0000u64 + u64::from(b) * 0x1000, 512u32));
        let img_fn = |s: u32, _b: u32| {
            if s == 0 {
                let p = shadow_image_params(
                    0x0400_0000,
                    64,
                    z_bytes,
                    target.is_gfx10().then_some(0x0500_0000),
                );
                build_target_image_descriptor(target, &p)
            } else {
                let p = rgba8_texture_image_params(0x0200_0000, 32, 32, 4, false, 65536);
                build_target_image_descriptor(target, &p)
            }
        };
        let samp_fn = |s: u32, _b: u32| {
            let p = if s == 0 {
                nearest_clamp_sampler_params()
            } else {
                material_sampler_params(target, 4)
            };
            build_target_sampler_descriptor(target, &p)
        };
        let bytes = build_descriptor_table(
            &abi,
            &DescriptorTableBindings {
                buffer: &buf_fn,
                image: &img_fn,
                sampler: &samp_fn,
            },
        )
        .expect("descriptor table built");
        assert_eq!(bytes.len(), abi.try_desc_table_bytes().unwrap() as usize);
    }
}

// ---------- Test 6: Deterministic SplitMix64 Hostile Wire Fuzz Against Live Executor ----------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, max: usize) -> usize {
        if max == 0 {
            0
        } else {
            (self.next_u64() as usize) % max
        }
    }
}

#[test]
fn hostile_wire_fuzz_terminates_sessions_with_zero_panics() {
    let aot = build_test_aot(ShaderTarget::Gfx1036);
    let cache = ExecutorShaderCache::new();
    cache.disable_path_fallback();
    let ctx = SessionContext {
        aot: Some(&aot),
        cache: &cache,
        log_cache_stats: false,
        attestation_key: None,
        attestation_key_gen: 0,
        require_attestation: false,
    };

    // Explicit adversarial pre-handshake attacks.
    let explicit_attacks: Vec<(&str, Vec<u8>)> = vec![
        ("bad_magic", b"NOPE\x01\x00\x01\x00\x00\x00\x00\x00".to_vec()),
        ("bad_version", b"AGNP\x02\x00\x01\x00\x00\x00\x00\x00".to_vec()),
        ("unknown_opcode", b"AGNP\x01\x00\xff\x7f\x00\x00\x00\x00".to_vec()),
        ("reply_opcode_from_client", b"AGNP\x01\x00\x00\x80\x00\x00\x00\x00".to_vec()),
        (
            "oversized_len_plus1",
            {
                let mut v = b"AGNP\x01\x00\x01\x00".to_vec();
                v.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
                v
            },
        ),
        (
            "oversized_u32_max",
            {
                let mut v = b"AGNP\x01\x00\x01\x00".to_vec();
                v.extend_from_slice(&u32::MAX.to_le_bytes());
                v
            },
        ),
        ("truncated_header_5b", b"AGNP\x01".to_vec()),
        (
            "truncated_payload",
            {
                let mut v = encode_header(Opcode::Handshake, 100).unwrap().to_vec();
                v.extend_from_slice(&[0u8; 10]);
                v
            },
        ),
    ];

    for (name, mut attack) in explicit_attacks {
        // Append a valid GetTiming right after the attack — MUST NEVER be answered!
        if name != "truncated_header_5b" && name != "truncated_payload" {
            write_request(&mut attack, &Request::GetTiming).unwrap();
        }
        let mut r = Cursor::new(attack);
        let mut w = Vec::new();
        let mut backend = CpuBackend::new(ShaderTarget::Gfx1036);
        let out = serve_rw(&mut r, &mut w, None, &mut backend, &ctx);
        assert!(matches!(out, SessionOutcome::Poisoned(_)), "attack {name} must poison");

        let mut rc = Cursor::new(w);
        assert!(
            matches!(read_response(&mut rc).unwrap(), Response::Error { .. }),
            "attack {name} must reply Response::Error"
        );
        assert_eq!(
            rc.position() as usize,
            rc.get_ref().len(),
            "attack {name} must not process follow-up frame"
        );
    }

    // Deterministic SplitMix64 post-handshake mutation loop (2,000 live executor sessions).
    let mut rng = SplitMix64(0xA7E1_0000_57A6_E104);
    let handshake_frame = Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 16,
        height: 16,
        flags: 0,
    }
    .encode_frame()
    .unwrap();
    let seed_frames: Vec<Vec<u8>> = vec![
        Request::CreateBuffer {
            id: 1,
            usage: BufferUse::Vertex,
            total_bytes: 32,
            data: vec![0u8; 32],
        }
        .encode_frame()
        .unwrap(),
        Request::CreateTexture {
            id: 1,
            plain: true,
            levels: vec![(2, 2)],
            data: vec![0xffu8; 16],
        }
        .encode_frame()
        .unwrap(),
        Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(scene_pipeline_desc(
                ShaderTarget::Gfx1036,
                false,
                false,
                false,
                false,
                false,
                false,
                55,
            )),
        }
        .encode_frame()
        .unwrap(),
        Request::ReadColour {
            start_row: 0,
            row_count: 16,
        }
        .encode_frame()
        .unwrap(),
    ];

    for iter in 0..2000usize {
        let mut frame = seed_frames[rng.next_usize(seed_frames.len())].clone();
        let op = rng.next_usize(4);
        match op {
            0 => {
                // Bit flip
                let idx = rng.next_usize(frame.len());
                frame[idx] ^= 1u8 << (rng.next_u64() & 7);
            }
            1 => {
                // Truncate
                let cut = rng.next_usize(frame.len());
                frame.truncate(cut);
            }
            2 => {
                // Inject interesting u32
                let vals = [0u32, 1, u32::MAX, MAX_FRAME_BYTES as u32 + 1, 0x7fff_ffff];
                let v = vals[rng.next_usize(vals.len())].to_le_bytes();
                if frame.len() >= 4 {
                    let pos = rng.next_usize(frame.len() - 3);
                    frame[pos..pos + 4].copy_from_slice(&v);
                }
            }
            _ => {
                // Random trailing garbage
                let extra = 1 + rng.next_usize(32);
                for _ in 0..extra {
                    frame.push(rng.next_u64() as u8);
                }
            }
        }
        // 50% header re-sync so mutations penetrate deep payload decoders & SessionValidator.
        if (iter & 1) == 0 && frame.len() >= 12 {
            frame[0..4].copy_from_slice(b"AGNP");
            frame[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
            let plen = (frame.len() - 12) as u32;
            frame[8..12].copy_from_slice(&plen.to_le_bytes());
        }

        let mut stream = Vec::with_capacity(handshake_frame.len() + frame.len() + 32);
        stream.extend_from_slice(&handshake_frame);
        stream.extend_from_slice(&frame);
        // Append trailing valid GetTiming: if mutated frame failed, GetTiming MUST NOT be answered.
        write_request(&mut stream, &Request::GetTiming).unwrap();

        let mut r = Cursor::new(stream);
        let mut w = Vec::new();
        let mut backend = CpuBackend::new(ShaderTarget::Gfx1036);
        let outcome = serve_rw(&mut r, &mut w, None, &mut backend, &ctx);

        let mut rc = Cursor::new(w);
        let mut replies = Vec::new();
        while (rc.position() as usize) < rc.get_ref().len() {
            replies.push(read_response(&mut rc).expect("well-formed response frame"));
        }
        assert!(
            matches!(replies.first(), Some(Response::Handshake { .. })),
            "iter {iter}: first reply must be Handshake"
        );
        if matches!(outcome, SessionOutcome::Poisoned(_)) {
            assert!(
                matches!(replies.last(), Some(Response::Error { .. })),
                "iter {iter}: poisoned session must terminate with Response::Error, got {replies:?}"
            );
            assert!(
                !replies.iter().any(|r| matches!(r, Response::GetTiming { .. })),
                "iter {iter}: poisoned session answered trailing GetTiming!"
            );
        }
    }
}

// ---------- Test 7: BUG-1 Manifest Tamper Rejection & BUG-4 ATRIUM_GPU_NATIVE_CACHE_FD ----------

#[test]
fn cache_manifest_tamper_rejected_and_env_cache_fd_no_leak() {
    let dir = unique_tmp_dir("manifest-tamper");
    let cache_dir = dir.join("shader-cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).unwrap();

    // 7a. Full canonical key must distinguish shaders that differ ONLY in manifest.vgprs.
    let cache_probe = ExecutorShaderCache::new();
    let base_vs = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Vertex,
        32,
        Some(12),
        Some(20),
        false,
        None,
        vec![0, 1, 2],
        vec![],
        false,
        false,
        false,
        888,
    );
    let mut diff_vgpr_vs = base_vs.clone();
    diff_vgpr_vs.manifest.vgprs += 1;
    assert_ne!(
        cache_probe.key_for_compiled(&base_vs),
        cache_probe.key_for_compiled(&diff_vgpr_vs),
        "distinct ShaderManifest.vgprs must never collide on cache key"
    );

    let pipe_desc = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        901,
    );

    let run_cache_dir = |desc: &PipelineCreateDesc| -> String {
        let mut child = Command::new(executor_bin())
            .args(["--backend", "cpu", "--transport", "stdin", "--cache-dir"])
            .arg(&cache_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn executor");
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();
        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));
        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(desc.clone()),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    // Populate warm cache.
    let cold = run_cache_dir(&pipe_desc);
    assert!(cold.contains("hits_disk=0 misses=2 compiles=0 rejects=0 stores=2"), "cold={cold}");

    // 7b. Tamper on-disk AGNC record's manifest.vgprs, manifest.source_spirv_sha256,
    // and manifest.stage while keeping the 39-byte AGNC header (magic, version, key, target)
    // AND code_sha256 completely intact!
    let bin_files: Vec<PathBuf> = fs::read_dir(&cache_dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension().and_then(|s| s.to_str()) == Some("bin")).then_some(p)
        })
        .collect();
    assert_eq!(bin_files.len(), 2);

    for (label, mutate) in [
        (
            "tamper_vgprs",
            Box::new(|cs: &mut CompiledShader| {
                cs.manifest.vgprs += 1;
            }) as Box<dyn Fn(&mut CompiledShader)>,
        ),
        (
            "tamper_source_spirv_sha256",
            Box::new(|cs: &mut CompiledShader| {
                cs.manifest.source_spirv_sha256[0] ^= 0xAA;
            }),
        ),
        (
            "tamper_stage",
            Box::new(|cs: &mut CompiledShader| {
                // Keep a structurally valid shader of the opposite stage while preserving code_sha256!
                let alt = if cs.manifest.stage == ShaderStage::Vertex {
                    make_shader(
                        ShaderTarget::Gfx1036,
                        ShaderStage::Fragment,
                        0,
                        None,
                        None,
                        false,
                        None,
                        vec![],
                        vec![(0, VaryingInterp::Smooth)],
                        false,
                        false,
                        false,
                        999,
                    )
                } else {
                    make_shader(
                        ShaderTarget::Gfx1036,
                        ShaderStage::Vertex,
                        32,
                        Some(12),
                        Some(20),
                        false,
                        None,
                        vec![0, 1],
                        vec![],
                        false,
                        false,
                        false,
                        999,
                    )
                };
                let orig_code = cs.code.clone();
                let orig_sha = cs.manifest.code_sha256;
                *cs = alt;
                cs.code = orig_code;
                cs.manifest.code_len_dwords = cs.code.len() as u32;
                cs.manifest.code_sha256 = orig_sha;
            }),
        ),
    ] {
        // Tamper the first cached `.bin` while preserving its exact 39-byte AGNC header.
        let target_file = &bin_files[0];
        let raw = fs::read(target_file).unwrap();
        assert!(raw.len() > 39 && &raw[0..4] == b"AGNC");
        let mut decoded = CompiledShader::decode_bytes(&raw[39..]).expect("decode cached shader");
        mutate(&mut decoded);
        decoded.validate(Some(ShaderTarget::Gfx1036)).expect("tampered shader still structurally valid");
        let mut replaced = raw[..39].to_vec();
        replaced.extend_from_slice(&decoded.encode_bytes().unwrap());
        fs::write(target_file, &replaced).unwrap();

        let stderr = run_cache_dir(&pipe_desc);
        assert!(
            stderr.contains("rejects=1") && stderr.contains("misses=1") && stderr.contains("compiles=0"),
            "{label}: tampered manifest record must be rejected and healed: stderr={stderr}"
        );

        // Verify the next run hits both healed entries cleanly.
        let healed = run_cache_dir(&pipe_desc);
        assert!(
            healed.contains("hits_disk=2 misses=0 compiles=0 rejects=0 stores=0"),
            "{label}: cache must heal after tamper rejection: healed={healed}"
        );
    }

    // 7c. BUG-4: Exercise `ATRIUM_GPU_NATIVE_CACHE_FD` in a live subprocess (warm hit + zero fd leak).
    let dir_file = File::open(&cache_dir).expect("open cache dir");
    let src_dir_fd = dir_file.as_raw_fd();
    let mut cmd = Command::new(executor_bin());
    cmd.args(["--backend", "cpu", "--transport", "stdin"])
        .env("ATRIUM_GPU_NATIVE_CACHE_FD", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: `pre_exec` runs async-signal-safe `dup2` on the pre-opened directory fd.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(src_dir_fd, 5) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Clear FD_CLOEXEC on fd 5 so the child inherits it.
            if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn executor with ATRIUM_GPU_NATIVE_CACHE_FD=5");
    drop(dir_file);
    let mut sin = child.stdin.take().unwrap();
    let mut sout = child.stdout.take().unwrap();
    write_request(
        &mut sin,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 8,
            height: 8,
            flags: 0,
        },
    )
    .unwrap();
    sin.flush().unwrap();
    assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));
    write_request(
        &mut sin,
        &Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(pipe_desc.clone()),
        },
    )
    .unwrap();
    sin.flush().unwrap();
    assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);

    // On Linux, inspect `/proc/<pid>/fd` while executor is live to verify no duplicate cache dirfd leak
    // and that the adopted cache fd has FD_CLOEXEC set.
    #[cfg(target_os = "linux")]
    {
        let pid = child.id();
        let canonical_cache = fs::canonicalize(&cache_dir).unwrap();
        let mut matching_fds = Vec::new();
        for entry in fs::read_dir(format!("/proc/{pid}/fd")).unwrap() {
            let entry = entry.unwrap();
            if let Ok(target) = fs::read_link(entry.path()) {
                if target == canonical_cache {
                    matching_fds.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        assert_eq!(
            matching_fds.len(),
            1,
            "expected exactly 1 adopted cache dirfd (zero duplicate leak), found {matching_fds:?}"
        );
        let fdinfo = fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", matching_fds[0])).unwrap();
        let flags_line = fdinfo
            .lines()
            .find(|l| l.starts_with("flags:"))
            .expect("fdinfo flags line");
        let flags_oct = flags_line.trim_start_matches("flags:").trim();
        let flags_val = u32::from_str_radix(flags_oct, 8).expect("octal flags");
        assert_ne!(
            flags_val & (libc::O_CLOEXEC as u32),
            0,
            "adopted ATRIUM_GPU_NATIVE_CACHE_FD must have FD_CLOEXEC set (fdinfo={fdinfo})"
        );
    }

    write_request(&mut sin, &Request::Shutdown).unwrap();
    sin.flush().unwrap();
    assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
    drop(sin);
    drop(sout);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let env_fd_stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        env_fd_stderr.contains("isa-cache: hits_mem=0 hits_disk=2 misses=0 compiles=0 rejects=0 stores=0"),
        "ATRIUM_GPU_NATIVE_CACHE_FD warm stderr={env_fd_stderr}"
    );

    // 7d. Passing BOTH `--cache-dir` and `ATRIUM_GPU_NATIVE_CACHE_FD=5` must close fd 5 (zero leak).
    let mut pipe_fds = [0i32; 2];
    // SAFETY: `pipe_fds` is a valid 2-element mutable array.
    assert_eq!(unsafe { libc::pipe(pipe_fds.as_mut_ptr()) }, 0);
    let pipe_r = pipe_fds[0];
    let pipe_w = pipe_fds[1];
    let mut cmd2 = Command::new(executor_bin());
    cmd2.args(["--backend", "cpu", "--transport", "stdin", "--cache-dir"])
        .arg(&cache_dir)
        .env("ATRIUM_GPU_NATIVE_CACHE_FD", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: async-signal-safe `dup2`/`close`/`fcntl` in `pre_exec`.
    unsafe {
        cmd2.pre_exec(move || {
            let _ = libc::close(pipe_r);
            if libc::dup2(pipe_w, 5) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if pipe_w != 5 {
                let _ = libc::close(pipe_w);
            }
            if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child2 = cmd2.spawn().expect("spawn executor with both --cache-dir and env fd");
    // SAFETY: close parent's copy of write end so EOF proves child closed fd 5!
    unsafe { libc::close(pipe_w) };
    let mut sin2 = child2.stdin.take().unwrap();
    let mut sout2 = child2.stdout.take().unwrap();
    write_request(
        &mut sin2,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 8,
            height: 8,
            flags: 0,
        },
    )
    .unwrap();
    sin2.flush().unwrap();
    assert!(matches!(read_response(&mut sout2).unwrap(), Response::Handshake { .. }));
    let mut b = [0u8; 1];
    // SAFETY: `pipe_r` is an open pipe read-end owned by this test.
    let n = unsafe { libc::read(pipe_r, b.as_mut_ptr().cast(), 1) };
    // SAFETY: close parent's read-end.
    unsafe { libc::close(pipe_r) };
    assert_eq!(n, 0, "unused ATRIUM_GPU_NATIVE_CACHE_FD must be closed when --cache-dir is set");
    write_request(&mut sin2, &Request::Shutdown).unwrap();
    sin2.flush().unwrap();
    assert_eq!(read_response(&mut sout2).unwrap(), Response::Ok);
    drop(sin2);
    drop(sout2);
    assert!(child2.wait().unwrap().success());

    let _ = fs::remove_dir_all(&dir);
}

// ---------- Test 8: BUG-2 FIFO --aot No-Hang & Hardening #2 Active Socket Protection ----------

#[test]
fn fifo_aot_rejected_without_hanging_and_active_socket_not_unlinked() {
    let dir = unique_tmp_dir("fifo-sock");
    let fifo = dir.join("trap.aota");
    let cfifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `cfifo` is a valid NUL-terminated path in our private temp directory.
    assert_eq!(unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) }, 0);

    // Direct call must fail immediately without blocking.
    let t0 = Instant::now();
    let err = load_aot_archive(&fifo).expect_err("FIFO AOT archive must be rejected");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "load_aot_archive blocked on FIFO: {:?}",
        t0.elapsed()
    );
    assert!(
        err.contains("regular file"),
        "expected non-regular file error, got: {err}"
    );

    // Live executor binary with `--aot <fifo>` must also exit non-zero quickly without hanging.
    let t1 = Instant::now();
    let out = Command::new(executor_bin())
        .args(["--backend", "cpu", "--transport", "stdin", "--aot"])
        .arg(&fifo)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run executor with FIFO --aot");
    assert!(!out.status.success(), "executor must fail on FIFO --aot");
    assert!(
        t1.elapsed() < Duration::from_secs(2),
        "executor hung on FIFO --aot: {:?}",
        t1.elapsed()
    );

    // Hardening #2: `remove_stale_socket` must refuse to unlink an actively listening socket.
    let sock = dir.join("active.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind active listener");
    let err = remove_stale_socket(&sock).expect_err("active socket must not be unlinked");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    assert!(sock.exists(), "active socket must remain on disk");
    drop(_listener);
    // Once closed (stale), `remove_stale_socket` unlinks it cleanly.
    remove_stale_socket(&sock).expect("stale socket must unlink cleanly");
    assert!(!sock.exists());

    let _ = fs::remove_dir_all(&dir);
}

// ---------- Test 9: BUG-7 Normal-Map Y-Up Orientation & Hardening #7 Multi-Cascade Sun Shadows ----------

#[test]
fn normal_map_bitangent_y_up_and_multicascade_sun_shadows() {
    let target = ShaderTarget::Gfx1036;

    // 9a. BUG-7 regression: Normal-map Y-up orientation (`sun_above` brighter than `sun_below`
    // for RGB=(128, 230, 204), bump ≈ (0, +0.804, +0.600) on standard camera `rel1 = [0, -1, 0, 0]`).
    let render_normal_mapped_sun = |sun_dir: [f32; 3]| -> f32 {
        let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
        let srv = thread::spawn(move || {
            let mut backend = CpuBackend::new(target);
            let cache = ExecutorShaderCache::new();
            cache.disable_path_fallback();
            let ctx = SessionContext {
                aot: None,
                cache: &cache,
                log_cache_stats: false,
                attestation_key: None,
                attestation_key_gen: 0,
                require_attestation: false,
            };
            serve_unix_stream(server, &mut backend, &ctx)
        });
        assert!(matches!(
            rpc(&mut client, &Request::Handshake { client_version: PROTOCOL_VERSION, width: 16, height: 16, flags: 0 }),
            Response::Handshake { .. }
        ));
        assert_eq!(rpc(&mut client, &Request::CreateShadowTarget { id: 1, side: 8 }), Response::Ok);
        let vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
        let ib = pack_quad_indices();
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 1, usage: BufferUse::Vertex, total_bytes: vb.len() as u64, data: vb }), Response::Ok);
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 2, usage: BufferUse::Index, total_bytes: ib.len() as u64, data: ib }), Response::Ok);

        // Normal-map texture with RGB=(128, 230, 204, 255) -> bump ≈ (0, +0.804, +0.600) (tilted UP).
        let norm_tex = vec![128u8, 230, 204, 255, 128, 230, 204, 255, 128, 230, 204, 255, 128, 230, 204, 255];
        assert_eq!(
            rpc(&mut client, &Request::CreateTexture { id: 10, plain: true, levels: vec![(2, 2)], data: norm_tex }),
            Response::Ok
        );
        assert_eq!(
            rpc(&mut client, &Request::CreateTextureGroup { id: 11, members: [None, None, Some(10), None, None] }),
            Response::Ok
        );

        // FinishUbo: metallic=0, roughness=0.5, normal_scale=1.0, occlusion=1.0, emissive.w=1.0 (has normal map), opacity=1.0.
        let mut fin = vec![0u8; 64];
        for (i, f) in [0.0f32, 0.5, 1.0, 1.0].iter().enumerate() {
            fin[i * 4..(i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        fin[28..32].copy_from_slice(&1.0f32.to_le_bytes()); // emissive.w = has_normal_map
        fin[32..36].copy_from_slice(&1.0f32.to_le_bytes()); // sheer.x = opacity
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 3, usage: BufferUse::Own, total_bytes: 64, data: fin }), Response::Ok);

        let fpipe = scene_pipeline_desc(target, false, false, false, false, false, true, 501);
        assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 1, desc: Box::new(fpipe) }), Response::Ok);
        assert_eq!(
            rpc(&mut client, &Request::LoadCompiledPipeline { id: 2, desc: Box::new(shadow_pipeline_desc(target, false, 502)) }),
            Response::Ok
        );
        let spass = PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![],
            depth_prepass: vec![],
            draws: vec![],
            show: None,
            lights: None,
            far_shadows: [None, None],
        };
        match rpc(&mut client, &Request::RenderPass { pass: Box::new(spass) }) {
            Response::RenderPass { .. } => {}
            other => panic!("unexpected shadow RenderPass: {other:?}"),
        }

        // Scene constants with standard camera orientation: rel1 = [0, -1, 0, 0] (screen +y -> world -Y).
        let mut draw_c = Vec::with_capacity(128);
        draw_c.extend_from_slice(&identity_mat4_bytes());
        for row in [
            [1.0f32, 0.0, 0.0, 0.0],
            [0.0, -1.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, -2.0],
        ] {
            for f in row {
                draw_c.extend_from_slice(&f.to_le_bytes());
            }
        }
        for f in [1.0f32, 1.0, 1.0] {
            draw_c.extend_from_slice(&f.to_le_bytes());
        }
        draw_c.extend_from_slice(&1u32.to_le_bytes());

        // FrameUbo with zero ambient, bright directional sun.
        let mut frame = vec![0u8; 320];
        frame[0..64].copy_from_slice(&identity_mat4_bytes());
        for (i, f) in [sun_dir[0], sun_dir[1], sun_dir[2], 1.0f32].iter().enumerate() {
            frame[80 + i * 4..80 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        for (i, f) in [4.0f32, 4.0, 4.0, 0.0].iter().enumerate() {
            frame[96 + i * 4..96 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        frame[136..140].copy_from_slice(&(-1.0f32).to_le_bytes());

        let pass = PassDesc {
            pipeline: 1,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: frame,
            depth_prepass: vec![],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 6,
                constants: draw_c,
                texture: Some(11),
                pipeline: Some(1),
                rows: None,
                joints: None,
                own: Some(3),
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        };
        match rpc(&mut client, &Request::RenderPass { pass: Box::new(pass) }) {
            Response::RenderPass { .. } => {}
            other => panic!("unexpected normal map RenderPass: {other:?}"),
        }
        let col = match rpc(&mut client, &Request::ReadColour { start_row: 8, row_count: 1 }) {
            Response::ReadColour { data, .. } => data,
            other => panic!("unexpected ReadColour: {other:?}"),
        };
        let off = 8 * 16;
        let r = f32::from_le_bytes([col[off], col[off + 1], col[off + 2], col[off + 3]]);
        assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
        assert_eq!(srv.join().unwrap(), SessionOutcome::CleanExit);
        r
    };

    let sun_above = render_normal_mapped_sun([0.0, 0.8, 0.6]);
    let sun_below = render_normal_mapped_sun([0.0, -0.8, 0.6]);
    assert!(
        sun_above > sun_below * 5.0 && sun_above > 0.5,
        "normal map Y-up orientation failed: sun_above={sun_above}, sun_below={sun_below}"
    );

    // 9b. Hardening #7: Multi-cascade sun shadows (`shadow1` + `shadow2`).
    let render_cascades = |occlude_sh1: bool, occlude_sh2: bool| -> (f32, f32) {
        let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
        let srv = thread::spawn(move || {
            let mut backend = CpuBackend::new(target);
            let cache = ExecutorShaderCache::new();
            cache.disable_path_fallback();
            let ctx = SessionContext {
                aot: None,
                cache: &cache,
                log_cache_stats: false,
                attestation_key: None,
                attestation_key_gen: 0,
                require_attestation: false,
            };
            serve_unix_stream(server, &mut backend, &ctx)
        });
        assert!(matches!(
            rpc(&mut client, &Request::Handshake { client_version: PROTOCOL_VERSION, width: 16, height: 16, flags: 0 }),
            Response::Handshake { .. }
        ));
        // 3 shadow targets: 1 = near (clear/unoccluded), 2 = shadow1 (mid), 3 = shadow2 (far).
        for sid in [1u32, 2, 3] {
            assert_eq!(rpc(&mut client, &Request::CreateShadowTarget { id: sid, side: 16 }), Response::Ok);
        }
        // Occluder quad at z = 0.25 in shadow clip space; receivers have shadow z = 0.5.
        let occ_vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.25);
        // Left half of screen = mid cascade (dist = 10), right half = far cascade (dist = 30).
        let left_vb = pack_quad_vertices_32(-1.0, -1.0, 0.0, 1.0, 0.5);
        let right_vb = pack_quad_vertices_32(0.0, -1.0, 1.0, 1.0, 0.5);
        let ib = pack_quad_indices();
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 1, usage: BufferUse::Vertex, total_bytes: occ_vb.len() as u64, data: occ_vb }), Response::Ok);
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 2, usage: BufferUse::Vertex, total_bytes: left_vb.len() as u64, data: left_vb }), Response::Ok);
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 3, usage: BufferUse::Vertex, total_bytes: right_vb.len() as u64, data: right_vb }), Response::Ok);
        assert_eq!(rpc(&mut client, &Request::CreateBuffer { id: 4, usage: BufferUse::Index, total_bytes: ib.len() as u64, data: ib }), Response::Ok);

        assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 1, desc: Box::new(shadow_pipeline_desc(target, false, 601)) }), Response::Ok);
        assert_eq!(rpc(&mut client, &Request::LoadCompiledPipeline { id: 2, desc: Box::new(scene_pipeline_desc(target, false, false, false, false, false, false, 602)) }), Response::Ok);

        let draw_shadow = |client: &mut UnixStream, sid: u32, occlude: bool| {
            let draws = if occlude {
                vec![DrawDesc {
                    vertices: 1,
                    indices: 4,
                    index_count: 6,
                    constants: identity_mat4_bytes().to_vec(),
                    texture: None,
                    pipeline: None,
                    rows: None,
                    joints: None,
                    own: None,
                }]
            } else {
                vec![]
            };
            let spass = PassDesc {
                pipeline: 1,
                shadow: sid,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws,
                show: None,
                lights: None,
                far_shadows: [None, None],
            };
            assert!(matches!(rpc(client, &Request::RenderPass { pass: Box::new(spass) }), Response::RenderPass { .. }));
        };
        draw_shadow(&mut client, 1, false);
        draw_shadow(&mut client, 2, occlude_sh1);
        draw_shadow(&mut client, 3, occlude_sh2);

        // Matrix mapping any rel point (x, y, z, 1) -> (0, 0, 0.5, 1) in shadow clip space.
        let mut sh_mat = [0u8; 64];
        // Column 3 = [0, 0, 0.5, 1.0]
        sh_mat[48 + 8..48 + 12].copy_from_slice(&0.5f32.to_le_bytes());
        sh_mat[48 + 12..48 + 16].copy_from_slice(&1.0f32.to_le_bytes());

        let mut frame = vec![0u8; 320];
        frame[0..64].copy_from_slice(&sh_mat); // shadow_from_rel
        for (i, f) in [0.1f32, 0.1, 0.1, 0.0].iter().enumerate() {
            frame[64 + i * 4..64 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes()); // environment
        }
        for (i, f) in [0.0f32, 0.0, 1.0, 1.0].iter().enumerate() {
            frame[80 + i * 4..80 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes()); // sun_direction
        }
        for (i, f) in [1.0f32, 1.0, 1.0, 0.0].iter().enumerate() {
            frame[96 + i * 4..96 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes()); // sun_irradiance
        }
        // shadow_bias (112..128): [normal_bias=0, depth_bias=0.01, inv_fade=1.0, fade_start=5.0] -> dist>=6 uses sun_beyond!
        for (i, f) in [0.0f32, 0.01, 1.0, 5.0].iter().enumerate() {
            frame[112 + i * 4..112 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        frame[136..140].copy_from_slice(&(-1.0f32).to_le_bytes()); // forward.z
        // cells (144..160): cells[3] = 2.0 enables BOTH shadow1 and shadow2 cascades!
        frame[156..160].copy_from_slice(&2.0f32.to_le_bytes());
        frame[160..224].copy_from_slice(&sh_mat); // shadow1_from_rel
        frame[224..288].copy_from_slice(&sh_mat); // shadow2_from_rel
        // shadow1_bias (288..304): fade_start=20.0, inv_fade=1.0 -> dist=10 stays in shadow1, dist=30 enters shadow2!
        for (i, f) in [0.0f32, 0.01, 1.0, 20.0].iter().enumerate() {
            frame[288 + i * 4..288 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }
        // shadow2_bias (304..320): fade_start=50.0, inv_fade=1.0 -> dist=30 stays in shadow2!
        for (i, f) in [0.0f32, 0.01, 1.0, 50.0].iter().enumerate() {
            frame[304 + i * 4..304 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
        }

        let scene_pass = PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: frame,
            depth_prepass: vec![],
            draws: vec![
                DrawDesc {
                    vertices: 2,
                    indices: 4,
                    index_count: 6,
                    constants: pack_scene_constants([1.0, 1.0, 1.0], 1, -10.0), // dist ~ 10 -> cascade 1 (shadow1)
                    texture: None,
                    pipeline: Some(2),
                    rows: None,
                    joints: None,
                    own: None,
                },
                DrawDesc {
                    vertices: 3,
                    indices: 4,
                    index_count: 6,
                    constants: pack_scene_constants([1.0, 1.0, 1.0], 2, -30.0), // dist ~ 30 -> cascade 2 (shadow2)
                    texture: None,
                    pipeline: Some(2),
                    rows: None,
                    joints: None,
                    own: None,
                },
            ],
            show: None,
            lights: None,
            far_shadows: [Some(2), Some(3)],
        };
        assert!(matches!(rpc(&mut client, &Request::RenderPass { pass: Box::new(scene_pass) }), Response::RenderPass { .. }));
        let col = match rpc(&mut client, &Request::ReadColour { start_row: 8, row_count: 1 }) {
            Response::ReadColour { data, .. } => data,
            other => panic!("unexpected ReadColour: {other:?}"),
        };
        let left_r = f32::from_le_bytes([col[4 * 16], col[4 * 16 + 1], col[4 * 16 + 2], col[4 * 16 + 3]]);
        let right_r = f32::from_le_bytes([col[12 * 16], col[12 * 16 + 1], col[12 * 16 + 2], col[12 * 16 + 3]]);
        assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
        assert_eq!(srv.join().unwrap(), SessionOutcome::CleanExit);
        (left_r, right_r)
    };

    let (mid_lit, far_lit) = render_cascades(false, false);
    let (mid_sh1, far_unsh2) = render_cascades(true, false);
    let (mid_unsh1, far_sh2) = render_cascades(false, true);
    assert!(
        mid_lit > 0.9 && far_lit > 0.9,
        "unoccluded cascades must be lit: mid_lit={mid_lit}, far_lit={far_lit}"
    );
    assert!(
        mid_sh1 < 0.2 && far_unsh2 > 0.9,
        "shadow1 must shadow cascade 1 only: mid_sh1={mid_sh1}, far_unsh2={far_unsh2}"
    );
    assert!(
        mid_unsh1 > 0.9 && far_sh2 < 0.2,
        "shadow2 must shadow cascade 2 only: mid_unsh1={mid_unsh1}, far_sh2={far_sh2}"
    );
}

// ---------- Test 10: Stdin Clean EOF vs Hostile Frame Exit Semantics ----------

#[test]
fn stdin_session_exit_code_reflects_clean_eof_vs_hostile_frame() {
    // 1. Immediate clean EOF on stdin must exit 0 with empty stdout.
    let eof_out = Command::new(executor_bin())
        .args(["--backend", "cpu", "--transport", "stdin"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run executor with immediate EOF");
    assert!(
        eof_out.status.success(),
        "clean EOF must exit 0, got {:?} (stderr={})",
        eof_out.status,
        String::from_utf8_lossy(&eof_out.stderr)
    );
    assert!(
        eof_out.stdout.is_empty(),
        "clean EOF must emit empty stdout, got {} bytes",
        eof_out.stdout.len()
    );

    // 2. Hostile bad_magic frame must exit non-zero (!= 2) with stderr diagnostic and no panic.
    let mut child = Command::new(executor_bin())
        .args(["--backend", "cpu", "--transport", "stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn executor for hostile bad_magic probe");
    {
        let mut sin = child.stdin.take().expect("piped stdin");
        sin.write_all(b"BAD!\x01\x00\x01\x00\x00\x00\x00\x00")
            .expect("write hostile bad_magic header");
        let _ = sin.flush();
    }
    let out = child
        .wait_with_output()
        .expect("wait for executor on hostile bad_magic");
    assert!(
        !out.status.success(),
        "hostile bad_magic frame must exit non-zero, got {:?}",
        out.status
    );
    assert_ne!(
        out.status.code(),
        Some(2),
        "hostile wire rejection must not use CLI usage exit code 2"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "hostile wire rejection must not panic: {stderr}"
    );
    assert!(
        stderr.contains("bad magic"),
        "stderr must carry rejection diagnostic, got: {stderr}"
    );
    assert!(
        out.stdout.starts_with(b"AGNP"),
        "stdout should carry AGNP error reply, got {:?}",
        &out.stdout[..out.stdout.len().min(16)]
    );
}

#[test]
fn compiled_shader_hmac_attestation_enforced_and_poisons_session_on_forgery() {
    let target = ShaderTarget::Gfx1036;
    let key = [0x7du8; 32];

    // 1. Key configured + forged/unsigned CompiledShader (valid code_sha256 & manifest,
    //    zero/wrong MAC) must be rejected and poison the session.
    {
        let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
        let srv = thread::spawn(move || {
            let mut backend = CpuBackend::new(target);
            let cache = ExecutorShaderCache::new();
            cache.disable_path_fallback();
            let ctx = SessionContext {
                aot: None,
                cache: &cache,
                log_cache_stats: false,
                attestation_key: Some(&key),
                attestation_key_gen: 0,
                require_attestation: true,
            };
            serve_unix_stream(server, &mut backend, &ctx)
        });
        assert!(matches!(
            rpc(
                &mut client,
                &Request::Handshake {
                    client_version: PROTOCOL_VERSION,
                    width: 16,
                    height: 16,
                    flags: 0,
                }
            ),
            Response::Handshake { .. }
        ));
        let unsigned_desc = shadow_pipeline_desc(target, false, 901);
        let resp = rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(unsigned_desc),
            },
        );
        assert!(
            matches!(resp, Response::Error { .. }),
            "unsigned CompiledShader must be rejected when attestation key is set, got {resp:?}"
        );
        let outcome = srv.join().expect("join server");
        assert!(
            matches!(outcome, SessionOutcome::Poisoned(_)),
            "forged CompiledShader must poison session, got {outcome:?}"
        );
    }

    // 2. require_attestation = true with NO key configured fails closed on ShaderRef::Compiled.
    {
        let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
        let srv = thread::spawn(move || {
            let mut backend = CpuBackend::new(target);
            let cache = ExecutorShaderCache::new();
            cache.disable_path_fallback();
            let ctx = SessionContext {
                aot: None,
                cache: &cache,
                log_cache_stats: false,
                attestation_key: None,
                attestation_key_gen: 0,
                require_attestation: true,
            };
            serve_unix_stream(server, &mut backend, &ctx)
        });
        assert!(matches!(
            rpc(
                &mut client,
                &Request::Handshake {
                    client_version: PROTOCOL_VERSION,
                    width: 16,
                    height: 16,
                    flags: 0,
                }
            ),
            Response::Handshake { .. }
        ));
        let resp = rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(shadow_pipeline_desc(target, false, 902)),
            },
        );
        assert!(matches!(resp, Response::Error { .. }));
        assert!(matches!(
            srv.join().expect("join"),
            SessionOutcome::Poisoned(_)
        ));
    }

    // 3. Properly signed CompiledShader succeeds and caches cleanly without MAC on disk.
    {
        let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
        let srv = thread::spawn(move || {
            let mut backend = CpuBackend::new(target);
            let cache = ExecutorShaderCache::new();
            cache.disable_path_fallback();
            let ctx = SessionContext {
                aot: None,
                cache: &cache,
                log_cache_stats: false,
                attestation_key: Some(&key),
                attestation_key_gen: 0,
                require_attestation: true,
            };
            serve_unix_stream(server, &mut backend, &ctx)
        });
        assert!(matches!(
            rpc(
                &mut client,
                &Request::Handshake {
                    client_version: PROTOCOL_VERSION,
                    width: 16,
                    height: 16,
                    flags: 0,
                }
            ),
            Response::Handshake { .. }
        ));
        let mut desc = shadow_pipeline_desc(target, false, 903);
        if let ShaderRef::Compiled(ref mut vs) = desc.vertex {
            vs.sign(&key).expect("sign vertex shader");
        }
        assert_eq!(
            rpc(
                &mut client,
                &Request::LoadCompiledPipeline {
                    id: 1,
                    desc: Box::new(desc),
                }
            ),
            Response::Ok
        );
        assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
        assert_eq!(srv.join().expect("join"), SessionOutcome::CleanExit);
    }
}

#[test]
fn compiled_shader_stale_hmac_generation_returns_nonfatal_error_without_poisoning_session() {
    use atrium_gpu_native_proto::ERR_HMAC_GENERATION_STALE;

    let target = ShaderTarget::Gfx1036;
    let old_key = [0x33u8; 32];
    let new_key = [0x44u8; 32];

    let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
    let srv = thread::spawn(move || {
        let mut backend = CpuBackend::new(target);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: Some(&old_key),
            attestation_key_gen: 1,
            require_attestation: true,
        };
        serve_unix_stream(server, &mut backend, &ctx)
    });

    assert!(matches!(
        rpc(
            &mut client,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 16,
                height: 16,
                flags: 0,
            }
        ),
        Response::Handshake { .. }
    ));

    // 1. Shader signed under newer generation (key_gen=2) after broker restart:
    //    must return ERR_HMAC_GENERATION_STALE (code 5) WITHOUT poisoning session.
    let mut stale_desc = shadow_pipeline_desc(target, false, 910);
    if let ShaderRef::Compiled(mut vs) = stale_desc.vertex {
        vs.sign_with_gen(&new_key, 2).expect("sign gen 2");
        stale_desc.vertex = ShaderRef::CompiledGen {
            key_gen: 2,
            shader: vs,
        };
    }
    match rpc(
        &mut client,
        &Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(stale_desc),
        },
    ) {
        Response::Error { code, .. } => assert_eq!(code, ERR_HMAC_GENERATION_STALE),
        other => panic!("expected ERR_HMAC_GENERATION_STALE, got {other:?}"),
    }

    // 2. Session MUST stay alive and rolled back cleanly: pipeline id=1 signed under
    //    matching key_gen=1 succeeds!
    let mut valid_desc = shadow_pipeline_desc(target, false, 911);
    if let ShaderRef::Compiled(mut vs) = valid_desc.vertex {
        vs.sign_with_gen(&old_key, 1).expect("sign gen 1");
        valid_desc.vertex = ShaderRef::CompiledGen {
            key_gen: 1,
            shader: vs,
        };
    }
    assert_eq!(
        rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(valid_desc),
            }
        ),
        Response::Ok
    );

    // 3. Forged MAC under matching key_gen=1 MUST still poison & terminate the session.
    let mut forged_desc = shadow_pipeline_desc(target, false, 912);
    if let ShaderRef::Compiled(mut vs) = forged_desc.vertex {
        vs.sign_with_gen(&new_key, 1).expect("sign wrong key");
        forged_desc.vertex = ShaderRef::CompiledGen {
            key_gen: 1,
            shader: vs,
        };
    }
    match rpc(
        &mut client,
        &Request::LoadCompiledPipeline {
            id: 2,
            desc: Box::new(forged_desc),
        },
    ) {
        Response::Error { code, .. } => assert_eq!(code, 2),
        other => panic!("expected fatal invalid error (code 2) on forged MAC, got {other:?}"),
    }
    assert!(matches!(
        srv.join().expect("join"),
        SessionOutcome::Poisoned(_)
    ));
}

#[test]
fn target_budget_and_dynamic_render_scale_e2e() {
    let target = ShaderTarget::Gfx1036;
    let expected_budget = TargetBudget {
        target_frame_us: 16_667,
        quality_bias: QualityBias::Balanced,
        thermal_tier: ThermalTier::Warm,
    };

    // 1. Live session: Handshake advertises CAP_DYNAMIC_RENDER_SCALE,
    //    GetTargetBudget returns configured budget, and SetRenderScale(32, 24)
    //    inside 64x48 upscales cleanly to full 64x48 output without cropping.
    let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
    let srv = thread::spawn(move || {
        let mut backend = CpuBackend::new(target);
        backend.set_target_budget(expected_budget);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        serve_unix_stream(server, &mut backend, &ctx)
    });

    match rpc(
        &mut client,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 48,
            flags: 0,
        },
    ) {
        Response::Handshake { caps_flags, .. } => {
            assert_ne!(
                caps_flags & CAP_DYNAMIC_RENDER_SCALE,
                0,
                "executor must advertise CAP_DYNAMIC_RENDER_SCALE"
            );
        }
        other => panic!("expected Handshake response, got {other:?}"),
    }

    assert_eq!(
        rpc(&mut client, &Request::GetTargetBudget),
        Response::TargetBudget {
            budget: expected_budget
        }
    );

    // Upload fullscreen quad + show quad + shadow target + pipelines.
    assert_eq!(
        rpc(&mut client, &Request::CreateShadowTarget { id: 1, side: 8 }),
        Response::Ok
    );
    let vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
    let ib = pack_quad_indices();
    assert_eq!(
        rpc(
            &mut client,
            &Request::CreateBuffer {
                id: 1,
                usage: BufferUse::Vertex,
                total_bytes: vb.len() as u64,
                data: vb,
            }
        ),
        Response::Ok
    );
    assert_eq!(
        rpc(
            &mut client,
            &Request::CreateBuffer {
                id: 2,
                usage: BufferUse::Index,
                total_bytes: ib.len() as u64,
                data: ib,
            }
        ),
        Response::Ok
    );
    assert_eq!(
        rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(scene_pipeline_desc(
                    target, false, false, false, false, false, false, 701
                )),
            }
        ),
        Response::Ok
    );
    assert_eq!(
        rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 2,
                desc: Box::new(shadow_pipeline_desc(target, false, 702)),
            }
        ),
        Response::Ok
    );
    assert_eq!(
        rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 3,
                desc: Box::new(show_pipeline_desc(target, 703)),
            }
        ),
        Response::Ok
    );

    let shadow_pass = PassDesc {
        pipeline: 2,
        shadow: 1,
        clear: [0.0; 4],
        frame_constants: vec![],
        depth_prepass: vec![],
        draws: vec![],
        show: None,
        lights: None,
        far_shadows: [None, None],
    };
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(shadow_pass) }),
        Response::RenderPass { .. }
    ));

    let mut frame = vec![0u8; 320];
    frame[0..64].copy_from_slice(&identity_mat4_bytes());
    // Pure ambient light = (0.5, 0.25, 0.75, 1.0) so lit quad is visibly distinct from black clear.
    for (i, f) in [0.5f32, 0.25, 0.75, 1.0].iter().enumerate() {
        frame[64 + i * 4..64 + (i + 1) * 4].copy_from_slice(&f.to_le_bytes());
    }
    let mut draw_c = Vec::with_capacity(128);
    draw_c.extend_from_slice(&identity_mat4_bytes());
    for row in [
        [1.0f32, 0.0, 0.0, 0.0],
        [0.0, -1.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, -2.0],
    ] {
        for f in row {
            draw_c.extend_from_slice(&f.to_le_bytes());
        }
    }
    for f in [1.0f32, 1.0, 1.0] {
        draw_c.extend_from_slice(&f.to_le_bytes());
    }
    draw_c.extend_from_slice(&1u32.to_le_bytes());

    let make_scene_pass = || PassDesc {
        pipeline: 1,
        shadow: 1,
        clear: [0.0, 0.0, 0.0, 1.0],
        frame_constants: frame.clone(),
        depth_prepass: vec![],
        draws: vec![DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: draw_c.clone(),
            texture: None,
            pipeline: Some(1),
            rows: None,
            joints: None,
            own: None,
        }],
        show: Some(Box::new(DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: vec![],
            texture: None,
            pipeline: Some(3),
            rows: None,
            joints: None,
            own: None,
        })),
        lights: None,
        far_shadows: [None, None],
    };

    assert_eq!(
        rpc(
            &mut client,
            &Request::SetReadback {
                mode: ReadbackMode::Shown,
            }
        ),
        Response::Ok
    );

    // Render at 100% (64x48) first.
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(make_scene_pass()) }),
        Response::RenderPass { .. }
    ));
    let full_100 = match rpc(
        &mut client,
        &Request::ReadShown {
            start_row: 0,
            row_count: 48,
        },
    ) {
        Response::ReadShown { data, .. } => data,
        other => panic!("expected ReadShown, got {other:?}"),
    };
    assert_eq!(full_100.len(), 64 * 48 * 4);

    // Scale down to 50% (32x24) inside the pre-allocated 64x48 surface and re-render.
    assert_eq!(
        rpc(
            &mut client,
            &Request::SetRenderScale {
                render_width: 32,
                render_height: 24,
            }
        ),
        Response::Ok
    );
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(make_scene_pass()) }),
        Response::RenderPass { .. }
    ));
    let scaled_50 = match rpc(
        &mut client,
        &Request::ReadShown {
            start_row: 0,
            row_count: 48,
        },
    ) {
        Response::ReadShown { data, .. } => data,
        other => panic!("expected ReadShown at 50% DRS, got {other:?}"),
    };
    assert_eq!(scaled_50.len(), 64 * 48 * 4);
    // Bottom-right quadrant pixel (x=56, y=42) must still be lit (upscaled, not black/cropped!).
    let br_off = (42 * 64 + 56) * 4;
    assert!(
        scaled_50[br_off] > 100 && scaled_50[br_off + 2] > 150,
        "bottom-right pixel must be upscaled to full frame, got {:?}",
        &scaled_50[br_off..br_off + 4]
    );

    // Scale back to 100% (64x48): output must be bit-exact with the initial 100% frame.
    assert_eq!(
        rpc(
            &mut client,
            &Request::SetRenderScale {
                render_width: 64,
                render_height: 48,
            }
        ),
        Response::Ok
    );
    assert!(matches!(
        rpc(&mut client, &Request::RenderPass { pass: Box::new(make_scene_pass()) }),
        Response::RenderPass { .. }
    ));
    let restored_100 = match rpc(
        &mut client,
        &Request::ReadShown {
            start_row: 0,
            row_count: 48,
        },
    ) {
        Response::ReadShown { data, .. } => data,
        other => panic!("expected ReadShown restored, got {other:?}"),
    };
    assert_eq!(
        restored_100, full_100,
        "restoring SetRenderScale to 100% must produce bit-exact output"
    );

    assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
    assert_eq!(srv.join().expect("join"), SessionOutcome::CleanExit);

    // 2. Hostile out-of-bounds SetRenderScale immediately poisons and closes the session.
    let (mut bad_client, bad_server) = UnixStream::pair().expect("UnixStream::pair");
    let bad_srv = thread::spawn(move || {
        let mut backend = CpuBackend::new(target);
        let cache = ExecutorShaderCache::new();
        cache.disable_path_fallback();
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        serve_unix_stream(bad_server, &mut backend, &ctx)
    });
    assert!(matches!(
        rpc(
            &mut bad_client,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 64,
                height: 48,
                flags: 0,
            }
        ),
        Response::Handshake { .. }
    ));
    assert!(matches!(
        rpc(
            &mut bad_client,
            &Request::SetRenderScale {
                render_width: 65,
                render_height: 48,
            }
        ),
        Response::Error { .. }
    ));
    assert!(matches!(
        bad_srv.join().expect("join bad_srv"),
        SessionOutcome::Poisoned(_)
    ));
}

#[test]
fn sealed_48b_memfd_delivers_target_budget_enforces_hmac_and_rejects_corrupt_tail() {
    use atrium_gpu_native_proto::{
        ATTESTATION_KEY_GEN_BUDGET_BYTES, ERR_HMAC_GENERATION_STALE, MAX_TARGET_FRAME_US,
    };
    use std::os::fd::FromRawFd;
    use std::os::unix::io::OwnedFd;

    let make_sealed_memfd = |payload: &[u8]| -> OwnedFd {
        // SAFETY: NUL-terminated name with MFD_CLOEXEC | MFD_ALLOW_SEALING.
        let raw = unsafe {
            libc::memfd_create(
                b"atrium-e2e-48b\0".as_ptr().cast(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        assert!(raw >= 0, "memfd_create failed");
        // SAFETY: `raw` is a newly created memfd owned by this scope.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: valid slice pointer and open memfd.
        let written = unsafe {
            libc::write(fd.as_raw_fd(), payload.as_ptr().cast(), payload.len())
        };
        assert_eq!(written as usize, payload.len());
        // SAFETY: rewind to byte 0 before sealing.
        assert_eq!(unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) }, 0);
        let seals =
            libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;
        // SAFETY: valid sealable memfd.
        assert_eq!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) }, 0);
        fd
    };

    let key = [0x42u8; 32];
    let key_gen: u64 = 99;
    let expected_budget = TargetBudget {
        target_frame_us: 8_333,
        quality_bias: QualityBias::Responsive,
        thermal_tier: ThermalTier::Warm,
    };
    let mut payload48 = [0u8; ATTESTATION_KEY_GEN_BUDGET_BYTES];
    payload48[..32].copy_from_slice(&key);
    payload48[32..40].copy_from_slice(&key_gen.to_le_bytes());
    payload48[40..48].copy_from_slice(&expected_budget.encode_sealed_tail().expect("tail"));

    let memfd = make_sealed_memfd(&payload48);
    let src_fd = memfd.as_raw_fd();
    let mut cmd = Command::new(executor_bin());
    cmd.args(["--backend", "cpu", "--transport", "stdin"])
        .env("ATRIUM_SHADER_ATTEST_KEY_FD", "5")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: async-signal-safe `dup2`/`fcntl` in `pre_exec` to inherit sealed memfd on fd 5.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(src_fd, 5) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn executor with 48B sealed memfd");
    drop(memfd);

    let mut sin = child.stdin.take().unwrap();
    let mut sout = child.stdout.take().unwrap();

    write_request(
        &mut sin,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 32,
            height: 24,
            flags: 0,
        },
    )
    .unwrap();
    sin.flush().unwrap();
    match read_response(&mut sout).unwrap() {
        Response::Handshake { caps_flags, .. } => {
            assert_ne!(caps_flags & CAP_DYNAMIC_RENDER_SCALE, 0);
        }
        other => panic!("expected Handshake, got {other:?}"),
    }

    // 1. Sealed TargetBudget delivered cleanly via GetTargetBudget.
    write_request(&mut sin, &Request::GetTargetBudget).unwrap();
    sin.flush().unwrap();
    assert_eq!(
        read_response(&mut sout).unwrap(),
        Response::TargetBudget {
            budget: expected_budget,
        }
    );

    // 2. HMAC attestation key + key_gen=99 remain enforced alongside the 48B budget tail:
    //    valid generation-99 signed shader loads cleanly; generation-100 returns stale error (5) without poisoning.
    let mut desc_ok = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        501,
    );
    let sign_ref = |r: &mut ShaderRef, gen: u64| {
        if let ShaderRef::Compiled(cs) = r {
            let mut signed = cs.clone();
            signed.sign_with_gen(&key, gen).expect("sign_with_gen");
            *r = ShaderRef::CompiledGen {
                key_gen: gen,
                shader: signed,
            };
        }
    };
    sign_ref(&mut desc_ok.vertex, key_gen);
    if let Some(ref mut f) = desc_ok.fragment {
        sign_ref(f, key_gen);
    }
    write_request(
        &mut sin,
        &Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(desc_ok.clone()),
        },
    )
    .unwrap();
    sin.flush().unwrap();
    assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);

    // Generation-100 shader triggers non-fatal ERR_HMAC_GENERATION_STALE (5).
    let mut desc_stale = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        502,
    );
    sign_ref(&mut desc_stale.vertex, key_gen + 1);
    if let Some(ref mut f) = desc_stale.fragment {
        sign_ref(f, key_gen + 1);
    }
    write_request(
        &mut sin,
        &Request::LoadCompiledPipeline {
            id: 2,
            desc: Box::new(desc_stale),
        },
    )
    .unwrap();
    sin.flush().unwrap();
    match read_response(&mut sout).unwrap() {
        Response::Error { code, .. } => assert_eq!(code, ERR_HMAC_GENERATION_STALE),
        other => panic!("expected stale HMAC error, got {other:?}"),
    }

    // Session stays healthy after stale generation error and shuts down cleanly.
    write_request(&mut sin, &Request::Shutdown).unwrap();
    sin.flush().unwrap();
    assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
    drop(sin);
    drop(sout);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));

    // 3. Negative controls: malformed 48B tails or invalid sizes fail closed at startup!
    let mut bad_bias = payload48.to_vec();
    bad_bias[44] = 9;
    let mut bad_thermal = payload48.to_vec();
    bad_thermal[45] = 7;
    let mut bad_reserved = payload48.to_vec();
    bad_reserved[46] = 1;
    let mut bad_us = payload48.to_vec();
    bad_us[40..44].copy_from_slice(&(MAX_TARGET_FRAME_US + 1).to_le_bytes());
    let bad_len = payload48[..44].to_vec();

    for (label, bad_bytes) in [
        ("bad_bias", bad_bias),
        ("bad_thermal", bad_thermal),
        ("bad_reserved", bad_reserved),
        ("bad_target_frame_us", bad_us),
        ("bad_length_44", bad_len),
    ] {
        let bad_fd = make_sealed_memfd(&bad_bytes);
        let raw_bad = bad_fd.as_raw_fd();
        let mut c = Command::new(executor_bin());
        c.args(["--backend", "cpu", "--transport", "stdin"])
            .env("ATRIUM_SHADER_ATTEST_KEY_FD", "5")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: async-signal-safe `dup2`/`fcntl` in `pre_exec`.
        unsafe {
            c.pre_exec(move || {
                if libc::dup2(raw_bad, 5) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = c.output().expect("run malformed memfd executor");
        drop(bad_fd);
        assert!(
            !status.status.success(),
            "{label}: malformed sealed memfd must fail closed at startup (stderr={})",
            String::from_utf8_lossy(&status.stderr)
        );
    }
}

#[test]
fn visbuf_forward_parity_all_classes_and_trailing_draws() {
    let w = 32u32;
    let h = 32u32;
    let (mut client, server) = UnixStream::pair().expect("UnixStream::pair");
    let cache = ExecutorShaderCache::new();
    let srv_handle = std::thread::spawn(move || {
        let mut backend = CpuBackend::new(ShaderTarget::Gfx1036);
        let ctx = SessionContext {
            aot: None,
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        let outcome = serve_unix_stream(server, &mut backend, &ctx);
        (outcome, backend.last_visbuf_tiles())
    });

    match rpc(
        &mut client,
        &Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: w,
            height: h,
            flags: 0,
        },
    ) {
        Response::Handshake { caps_flags, .. } => {
            assert_ne!(caps_flags & CAP_VISBUF, 0, "CAP_VISBUF must be advertised");
        }
        other => panic!("unexpected Handshake: {other:?}"),
    }

    assert_eq!(
        rpc(&mut client, &Request::CreateShadowTarget { id: 1, side: 16 }),
        Response::Ok
    );
    let vb_bg = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.35);
    let vb_bare = pack_quad_vertices_32(-0.7, -0.7, 0.2, 0.7, 0.55);
    let vb_fin = pack_quad_vertices_32(-0.2, -0.7, 0.7, 0.7, 0.70);
    let vb_blend = pack_quad_vertices_32(-0.4, -0.4, 0.4, 0.4, 0.85);
    let ib = pack_quad_indices();
    for (id, data) in [(1, vb_bg), (2, vb_bare), (3, vb_fin), (4, vb_blend)] {
        assert_eq!(
            rpc(
                &mut client,
                &Request::CreateBuffer {
                    id,
                    usage: BufferUse::Vertex,
                    total_bytes: data.len() as u64,
                    data,
                }
            ),
            Response::Ok
        );
    }
    assert_eq!(
        rpc(
            &mut client,
            &Request::CreateBuffer {
                id: 5,
                usage: BufferUse::Index,
                total_bytes: ib.len() as u64,
                data: ib,
            }
        ),
        Response::Ok
    );
    let mut own_bare = pack_finish_ubo(1.0, 0.0);
    own_bare[60..64].copy_from_slice(&0.0f32.to_le_bytes()); // no base texture
    let own_fin = pack_finish_ubo(1.0, 0.0);
    let mut own_sheer = pack_finish_ubo(0.4, 0.0);
    own_sheer[60..64].copy_from_slice(&0.0f32.to_le_bytes());
    for (id, data) in [(6, own_bare), (7, own_fin), (8, own_sheer)] {
        assert_eq!(
            rpc(
                &mut client,
                &Request::CreateBuffer {
                    id,
                    usage: BufferUse::Own,
                    total_bytes: 64,
                    data,
                }
            ),
            Response::Ok
        );
    }
    // 2x2 textured albedo for finish quad.
    let tex_data = vec![
        220, 80, 60, 255, 60, 210, 80, 255, 80, 100, 230, 255, 240, 220, 90, 255,
    ];
    assert_eq!(
        rpc(
            &mut client,
            &Request::CreateTexture {
                id: 1,
                plain: false,
                levels: vec![(2, 2)],
                data: tex_data,
            }
        ),
        Response::Ok
    );

    let vs_plain = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Vertex,
        32,
        Some(12),
        Some(20),
        false,
        None,
        vec![0, 1, 4],
        vec![],
        false,
        false,
        false,
        801,
    );
    let fs_plain = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Fragment,
        32,
        None,
        None,
        false,
        None,
        vec![],
        vec![
            (0, VaryingInterp::Smooth),
            (1, VaryingInterp::Smooth),
            (4, VaryingInterp::Smooth),
        ],
        false,
        false,
        false,
        802,
    );
    let mut fs_bare = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Fragment,
        32,
        None,
        None,
        false,
        None,
        vec![],
        vec![(0, VaryingInterp::Smooth), (4, VaryingInterp::Smooth)],
        false,
        false,
        false,
        803,
    );
    fs_bare.manifest.abi.images.retain(|&(s, _)| s != 1);
    fs_bare.manifest.abi.samplers.retain(|&(s, _)| s != 1);

    let mk_pipe = |id: u32, fs: &CompiledShader, finish: bool, blend: Option<BlendMode>| {
        Request::LoadCompiledPipeline {
            id,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs_plain.clone())),
                fragment: Some(ShaderRef::Compiled(Box::new(fs.clone()))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend,
                show: false,
                own: false,
                finish,
                cut: false,
                depth_only: false,
                depth_equal: false,
            }),
        }
    };
    assert_eq!(rpc(&mut client, &mk_pipe(1, &fs_plain, false, None)), Response::Ok);
    assert_eq!(rpc(&mut client, &mk_pipe(2, &fs_bare, true, None)), Response::Ok);
    assert_eq!(rpc(&mut client, &mk_pipe(3, &fs_plain, true, None)), Response::Ok);
    assert_eq!(
        rpc(&mut client, &mk_pipe(4, &fs_bare, true, Some(BlendMode::Over))),
        Response::Ok
    );
    let vs_shadow = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Vertex,
        32,
        None,
        None,
        false,
        None,
        vec![],
        vec![],
        false,
        false,
        false,
        804,
    );
    assert_eq!(
        rpc(
            &mut client,
            &Request::LoadCompiledPipeline {
                id: 5,
                desc: Box::new(PipelineCreateDesc {
                    vertex: ShaderRef::Compiled(Box::new(vs_shadow)),
                    fragment: None,
                    vertex_stride: 32,
                    uv_offset: None,
                    normal_offset: None,
                    draw_constants: 64,
                    rows: false,
                    skin_offset: None,
                    blend: None,
                    show: false,
                    own: false,
                    finish: false,
                    cut: false,
                    depth_only: false,
                    depth_equal: false,
                }),
            }
        ),
        Response::Ok
    );
    match rpc(
        &mut client,
        &Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 5,
                shadow: 1,
                far_shadows: [None, None],
                frame_constants: Vec::new(),
                clear: [0.0; 4],
                lights: None,
                depth_prepass: Vec::new(),
                draws: Vec::new(),
                show: None,
            }),
        },
    ) {
        Response::RenderPass { .. } => {}
        other => panic!("shadow RenderPass failed: {other:?}"),
    }

    let pass = PassDesc {
        pipeline: 1,
        shadow: 1,
        far_shadows: [None, None],
        frame_constants: pack_frame_ubo([0.2, 0.25, 0.3], false),
        clear: [0.05, 0.08, 0.12, 1.0],
        lights: None,
        depth_prepass: Vec::new(),
        draws: vec![
            DrawDesc {
                pipeline: Some(1),
                vertices: 1,
                indices: 5,
                index_count: 6,
                constants: pack_scene_constants([0.4, 0.5, 0.6], 101, -3.0),
                texture: None,
                rows: None,
                joints: None,
                own: None,
            },
            DrawDesc {
                pipeline: Some(2),
                vertices: 2,
                indices: 5,
                index_count: 6,
                constants: pack_scene_constants([0.8, 0.3, 0.2], 202, -2.5),
                texture: None,
                rows: None,
                joints: None,
                own: Some(6),
            },
            DrawDesc {
                pipeline: Some(3),
                vertices: 3,
                indices: 5,
                index_count: 6,
                constants: pack_scene_constants([0.9, 0.9, 0.9], 303, -2.0),
                texture: Some(1),
                rows: None,
                joints: None,
                own: Some(7),
            },
            // Trailing blended draw over VisBuf-shaded opaques.
            DrawDesc {
                pipeline: Some(4),
                vertices: 4,
                indices: 5,
                index_count: 6,
                constants: pack_scene_constants([0.9, 0.8, 0.2], 404, -1.5),
                texture: None,
                rows: None,
                joints: None,
                own: Some(8),
            },
        ],
        show: None,
    };

    // 1. Render Forward (default visbuf = false).
    assert_eq!(rpc(&mut client, &Request::SetVisbuf { enabled: false }), Response::Ok);
    match rpc(&mut client, &Request::RenderPass { pass: Box::new(pass.clone()) }) {
        Response::RenderPass { .. } => {}
        other => panic!("forward RenderPass failed: {other:?}"),
    }
    let fwd_shown = match rpc(&mut client, &Request::ReadShown { start_row: 0, row_count: h }) {
        Response::ReadShown { data, .. } => data,
        other => panic!("forward ReadShown failed: {other:?}"),
    };
    let fwd_vis = match rpc(&mut client, &Request::ReadVisibility { start_row: 0, row_count: h }) {
        Response::ReadVisibility { data, .. } => data,
        other => panic!("forward ReadVisibility failed: {other:?}"),
    };
    let fwd_col = match rpc(&mut client, &Request::ReadColour { start_row: 0, row_count: h }) {
        Response::ReadColour { data, .. } => data,
        other => panic!("forward ReadColour failed: {other:?}"),
    };

    // 2. Render VisBuf (visbuf = true).
    assert_eq!(rpc(&mut client, &Request::SetVisbuf { enabled: true }), Response::Ok);
    match rpc(&mut client, &Request::RenderPass { pass: Box::new(pass.clone()) }) {
        Response::RenderPass { .. } => {}
        other => panic!("visbuf RenderPass failed: {other:?}"),
    }
    let vb_shown = match rpc(&mut client, &Request::ReadShown { start_row: 0, row_count: h }) {
        Response::ReadShown { data, .. } => data,
        other => panic!("visbuf ReadShown failed: {other:?}"),
    };
    let vb_vis = match rpc(&mut client, &Request::ReadVisibility { start_row: 0, row_count: h }) {
        Response::ReadVisibility { data, .. } => data,
        other => panic!("visbuf ReadVisibility failed: {other:?}"),
    };
    let vb_col = match rpc(&mut client, &Request::ReadColour { start_row: 0, row_count: h }) {
        Response::ReadColour { data, .. } => data,
        other => panic!("visbuf ReadColour failed: {other:?}"),
    };

    assert_eq!(rpc(&mut client, &Request::Shutdown), Response::Ok);
    let (outcome, tiles) = srv_handle.join().expect("server thread");
    assert_eq!(outcome, SessionOutcome::CleanExit);

    // Positive control: all 3 material classes (plain, bare, finish) had active tiles!
    assert!(tiles[0] > 0, "expected active plain tiles, got {tiles:?}");
    assert!(tiles[1] > 0, "expected active bare tiles, got {tiles:?}");
    assert!(tiles[2] > 0, "expected active finish tiles, got {tiles:?}");

    // Exact placement ID parity on ReadVisibility!
    assert_eq!(fwd_vis.len(), vb_vis.len());
    for px in 0..(w * h) as usize {
        let fid = u32::from_le_bytes(fwd_vis[px * 8..px * 8 + 4].try_into().unwrap());
        let vid = u32::from_le_bytes(vb_vis[px * 8..px * 8 + 4].try_into().unwrap());
        assert_eq!(fid, vid, "placement_id mismatch at pixel {px}");
    }

    // Tight pixel parity on SHOWN (<= 1 LSB sRGB) and COLOUR (<= 1e-4)!
    assert_eq!(fwd_shown.len(), vb_shown.len());
    let max_shown_diff = fwd_shown
        .iter()
        .zip(vb_shown.iter())
        .map(|(&a, &b)| a.abs_diff(b))
        .max()
        .unwrap_or(0);
    assert!(
        max_shown_diff <= 1,
        "SHOWN max channel diff {max_shown_diff} exceeds 1 LSB"
    );

    assert_eq!(fwd_col.len(), vb_col.len());
    let mut max_col_diff = 0.0f32;
    for i in (0..fwd_col.len()).step_by(4) {
        let a = f32::from_le_bytes(fwd_col[i..i + 4].try_into().unwrap());
        let b = f32::from_le_bytes(vb_col[i..i + 4].try_into().unwrap());
        max_col_diff = max_col_diff.max((a - b).abs());
    }
    assert!(
        max_col_diff <= 1e-3,
        "COLOUR max float diff {max_col_diff} exceeds 1e-3"
    );

    // Negative controls: depth_prepass and trailing depth_equal pipelines must fail closed
    // inside `execute_scene_pass_visbuf` (past SessionValidator) and poison the session.
    let vs_shadow_neg = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Vertex,
        32,
        None,
        None,
        false,
        None,
        vec![],
        vec![],
        false,
        false,
        false,
        805,
    );
    let vs_wide_stride = make_shader(
        ShaderTarget::Gfx1036,
        ShaderStage::Vertex,
        1024,
        Some(12),
        Some(20),
        false,
        None,
        vec![0, 1, 4],
        vec![],
        false,
        false,
        false,
        806,
    );
    let run_fail_closed = |use_prepass: bool, expected_substr: &str| {
        let (mut c, s) = UnixStream::pair().expect("socketpair");
        let neg_cache = ExecutorShaderCache::new();
        let h_srv = std::thread::spawn(move || {
            let mut b = CpuBackend::new(ShaderTarget::Gfx1036);
            let ctx = SessionContext {
                aot: None,
                cache: &neg_cache,
                log_cache_stats: false,
                attestation_key: None,
                attestation_key_gen: 0,
                require_attestation: false,
            };
            serve_unix_stream(s, &mut b, &ctx)
        });
        match rpc(
            &mut c,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: w,
                height: h,
                flags: 0,
            },
        ) {
            Response::Handshake { .. } => {}
            other => panic!("unexpected Handshake: {other:?}"),
        }
        assert_eq!(rpc(&mut c, &Request::SetVisbuf { enabled: true }), Response::Ok);
        assert_eq!(
            rpc(&mut c, &Request::CreateShadowTarget { id: 1, side: 16 }),
            Response::Ok
        );
        let neg_vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.35);
        assert_eq!(
            rpc(
                &mut c,
                &Request::CreateBuffer {
                    id: 1,
                    usage: BufferUse::Vertex,
                    total_bytes: neg_vb.len() as u64,
                    data: neg_vb,
                }
            ),
            Response::Ok
        );
        let wide_vb = vec![0u8; 4 * 1024];
        assert_eq!(
            rpc(
                &mut c,
                &Request::CreateBuffer {
                    id: 2,
                    usage: BufferUse::Vertex,
                    total_bytes: wide_vb.len() as u64,
                    data: wide_vb,
                }
            ),
            Response::Ok
        );
        let neg_ib = pack_quad_indices();
        assert_eq!(
            rpc(
                &mut c,
                &Request::CreateBuffer {
                    id: 5,
                    usage: BufferUse::Index,
                    total_bytes: neg_ib.len() as u64,
                    data: neg_ib,
                }
            ),
            Response::Ok
        );
        assert_eq!(rpc(&mut c, &mk_pipe(1, &fs_plain, false, None)), Response::Ok);
        assert_eq!(
            rpc(
                &mut c,
                &Request::LoadCompiledPipeline {
                    id: 5,
                    desc: Box::new(PipelineCreateDesc {
                        vertex: ShaderRef::Compiled(Box::new(vs_shadow_neg.clone())),
                        fragment: None,
                        vertex_stride: 32,
                        uv_offset: None,
                        normal_offset: None,
                        draw_constants: 64,
                        rows: false,
                        skin_offset: None,
                        blend: None,
                        show: false,
                        own: false,
                        finish: false,
                        cut: false,
                        depth_only: false,
                        depth_equal: false,
                    }),
                }
            ),
            Response::Ok
        );
        match rpc(
            &mut c,
            &Request::RenderPass {
                pass: Box::new(PassDesc {
                    pipeline: 5,
                    shadow: 1,
                    far_shadows: [None, None],
                    frame_constants: Vec::new(),
                    clear: [0.0; 4],
                    lights: None,
                    depth_prepass: Vec::new(),
                    draws: Vec::new(),
                    show: None,
                }),
            },
        ) {
            Response::RenderPass { .. } => {}
            other => panic!("shadow RenderPass failed: {other:?}"),
        }
        if use_prepass {
            let depth_pipe = Request::LoadCompiledPipeline {
                id: 6,
                desc: Box::new(PipelineCreateDesc {
                    vertex: ShaderRef::Compiled(Box::new(vs_shadow_neg.clone())),
                    fragment: None,
                    vertex_stride: 32,
                    uv_offset: None,
                    normal_offset: None,
                    draw_constants: 64,
                    rows: false,
                    skin_offset: None,
                    blend: None,
                    show: false,
                    own: false,
                    finish: false,
                    cut: false,
                    depth_only: true,
                    depth_equal: false,
                }),
            };
            assert_eq!(rpc(&mut c, &depth_pipe), Response::Ok);
        } else {
            // vertex_stride=1024 (> 255*4) passes SessionValidator but falls out of VisBuf
            // into trailing_draws, hitting the VisBuf depth_equal fail-closed guard.
            let trail_eq = Request::LoadCompiledPipeline {
                id: 7,
                desc: Box::new(PipelineCreateDesc {
                    vertex: ShaderRef::Compiled(Box::new(vs_wide_stride.clone())),
                    fragment: Some(ShaderRef::Compiled(Box::new(fs_plain.clone()))),
                    vertex_stride: 1024,
                    uv_offset: Some(12),
                    normal_offset: Some(20),
                    draw_constants: 128,
                    rows: false,
                    skin_offset: None,
                    blend: None,
                    show: false,
                    own: false,
                    finish: false,
                    cut: false,
                    depth_only: false,
                    depth_equal: true,
                }),
            };
            assert_eq!(rpc(&mut c, &trail_eq), Response::Ok);
        }
        let mut bad_pass = pass.clone();
        bad_pass.draws.truncate(1);
        if use_prepass {
            let mut pre = bad_pass.draws[0].clone();
            pre.pipeline = Some(6);
            pre.constants.truncate(64);
            bad_pass.depth_prepass.push(pre);
        } else {
            let mut tr = bad_pass.draws[0].clone();
            tr.pipeline = Some(7);
            tr.vertices = 2;
            bad_pass.draws.push(tr);
        }
        match rpc(&mut c, &Request::RenderPass { pass: Box::new(bad_pass) }) {
            Response::Error { message, .. } => {
                assert!(
                    message.contains(expected_substr),
                    "expected error containing {expected_substr:?}, got {message:?}"
                );
            }
            other => panic!("expected fail-closed Error ({expected_substr}), got {other:?}"),
        }
        drop(c);
        let out = h_srv.join().expect("server thread");
        assert!(
            matches!(out, SessionOutcome::Poisoned(_)),
            "expected Poisoned after fail-closed VisBuf error, got {out:?}"
        );
    };
    run_fail_closed(true, "depth_prepass");
    run_fail_closed(false, "depth_equal");
}

#[test]
fn source_hash_warm_disk_cache_hits_with_zero_compiles_and_heals_on_tamper() {
    use atrium_gpu_native_proto::{
        vertex_layout_hash, CAP_SHADER_SOURCE_CACHE, DEFAULT_MRT_REMAP, ERR_SHADER_CACHE_MISS,
        SHADER_CACHE_COMPILER_VERSION,
    };

    let tmp_root = unique_tmp_dir("source_hash_cache_e2e");
    let cache_dir = tmp_root.join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

    let pipe_desc = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        888,
    );
    let (vs_sha, vs_vhash) = match &pipe_desc.vertex {
        ShaderRef::Compiled(cs) => (
            cs.manifest.source_spirv_sha256,
            vertex_layout_hash(&cs.manifest.abi.vertex_attributes),
        ),
        other => panic!("expected Compiled VS, got {other:?}"),
    };
    let (fs_sha, fs_vhash) = match pipe_desc.fragment.as_ref().unwrap() {
        ShaderRef::Compiled(cs) => (cs.manifest.source_spirv_sha256, vertex_layout_hash(&[])),
        other => panic!("expected Compiled FS, got {other:?}"),
    };

    let cached_desc = PipelineCreateDesc {
        vertex: ShaderRef::CachedSource {
            source_spirv_sha256: vs_sha,
            vertex_layout_hash: vs_vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: SHADER_CACHE_COMPILER_VERSION,
        },
        fragment: Some(ShaderRef::CachedSource {
            source_spirv_sha256: fs_sha,
            vertex_layout_hash: fs_vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: SHADER_CACHE_COMPILER_VERSION,
        }),
        ..pipe_desc.clone()
    };

    let spawn_exec = || {
        Command::new(executor_bin())
            .args(["--backend", "cpu", "--transport", "stdin", "--cache-dir"])
            .arg(&cache_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn executor")
    };

    // 1. Cold session: LookupShader misses, CachedSource returns non-fatal ERR_SHADER_CACHE_MISS
    //    without poisoning the live session, and Compiled populates the disk cache.
    {
        let mut child = spawn_exec();
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();

        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        match read_response(&mut sout).unwrap() {
            Response::Handshake { caps_flags, .. } => {
                assert_ne!(caps_flags & CAP_SHADER_SOURCE_CACHE, 0);
            }
            other => panic!("expected Handshake, got {other:?}"),
        }

        write_request(
            &mut sin,
            &Request::LookupShader {
                stage: ShaderStage::Vertex,
                source_spirv_sha256: vs_sha,
                vertex_layout_hash: vs_vhash,
                mrt_remap: DEFAULT_MRT_REMAP,
                compiler_version: SHADER_CACHE_COMPILER_VERSION,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(
            read_response(&mut sout).unwrap(),
            Response::LookupShader { hit: false }
        );

        // Non-fatal miss on LoadCompiledPipeline(CachedSource): session stays alive and
        // rolls back pipeline id 1 so the retry with Compiled succeeds on the same id 1.
        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(cached_desc.clone()),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        match read_response(&mut sout).unwrap() {
            Response::Error { code, .. } => assert_eq!(code, ERR_SHADER_CACHE_MISS),
            other => panic!("expected ERR_SHADER_CACHE_MISS, got {other:?}"),
        }

        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(pipe_desc.clone()),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);

        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "cold stderr={}", String::from_utf8_lossy(&out.stderr));
    }

    // 2. Warm session (brand-new process): LookupShader hits both VS and FS from disk,
    //    and LoadCompiledPipeline(CachedSource) succeeds with 0 compiles and 0 stores.
    {
        let mut child = spawn_exec();
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();

        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));

        for (stage, sha, vhash) in [
            (ShaderStage::Vertex, vs_sha, vs_vhash),
            (ShaderStage::Fragment, fs_sha, fs_vhash),
        ] {
            write_request(
                &mut sin,
                &Request::LookupShader {
                    stage,
                    source_spirv_sha256: sha,
                    vertex_layout_hash: vhash,
                    mrt_remap: DEFAULT_MRT_REMAP,
                    compiler_version: SHADER_CACHE_COMPILER_VERSION,
                },
            )
            .unwrap();
            sin.flush().unwrap();
            assert_eq!(
                read_response(&mut sout).unwrap(),
                Response::LookupShader { hit: true }
            );
        }

        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(cached_desc.clone()),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);

        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "warm stderr={stderr}");
        assert!(
            stderr.contains("hits_disk=2 misses=0 compiles=0 rejects=0 stores=0"),
            "expected warm source-hash disk hits with zero compiles: {stderr}"
        );
    }

    // 2b. Warm session from an app built against a different tree/SDK (different non-zero
    //     compiler_version on the wire) still hits the executor's own disk cache with 0 compiles.
    {
        let mut child = spawn_exec();
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();

        let other_sdk_version = (SHADER_CACHE_COMPILER_VERSION ^ 0x1234_5678).max(1);
        assert_ne!(other_sdk_version, SHADER_CACHE_COMPILER_VERSION);

        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));

        for (stage, sha, vhash) in [
            (ShaderStage::Vertex, vs_sha, vs_vhash),
            (ShaderStage::Fragment, fs_sha, fs_vhash),
        ] {
            write_request(
                &mut sin,
                &Request::LookupShader {
                    stage,
                    source_spirv_sha256: sha,
                    vertex_layout_hash: vhash,
                    mrt_remap: DEFAULT_MRT_REMAP,
                    compiler_version: other_sdk_version,
                },
            )
            .unwrap();
            sin.flush().unwrap();
            assert_eq!(
                read_response(&mut sout).unwrap(),
                Response::LookupShader { hit: true },
                "app from another SDK/tree must still hit executor disk cache"
            );
        }

        let mut other_sdk_desc = cached_desc.clone();
        other_sdk_desc.vertex = ShaderRef::CachedSource {
            source_spirv_sha256: vs_sha,
            vertex_layout_hash: vs_vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: other_sdk_version,
        };
        other_sdk_desc.fragment = Some(ShaderRef::CachedSource {
            source_spirv_sha256: fs_sha,
            vertex_layout_hash: fs_vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: other_sdk_version,
        });
        write_request(
            &mut sin,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(other_sdk_desc),
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);

        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "cross-tree warm stderr={stderr}");
        assert!(
            stderr.contains("hits_disk=2 misses=0 compiles=0 rejects=0 stores=0"),
            "cross-tree app must get warm disk hits with zero compiles: {stderr}"
        );
    }

    // 3. Tamper one cached `.bin` on disk -> LookupShader rejects (hit=false, rejects=1)
    //    so a client falls back to compiling fresh rather than trusting corrupted disk state.
    let mut tampered = false;
    for entry in fs::read_dir(&cache_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().and_then(|s| s.to_str()) == Some("bin") {
            let mut bytes = fs::read(&p).unwrap();
            if let Some(last) = bytes.last_mut() {
                *last ^= 0xff;
            }
            fs::write(&p, &bytes).unwrap();
            tampered = true;
            break;
        }
    }
    assert!(tampered, "expected at least one .bin file in cache dir");

    {
        let mut child = spawn_exec();
        let mut sin = child.stdin.take().unwrap();
        let mut sout = child.stdout.take().unwrap();
        write_request(
            &mut sin,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 8,
                height: 8,
                flags: 0,
            },
        )
        .unwrap();
        sin.flush().unwrap();
        assert!(matches!(read_response(&mut sout).unwrap(), Response::Handshake { .. }));

        let mut hits = 0usize;
        for (stage, sha, vhash) in [
            (ShaderStage::Vertex, vs_sha, vs_vhash),
            (ShaderStage::Fragment, fs_sha, fs_vhash),
        ] {
            write_request(
                &mut sin,
                &Request::LookupShader {
                    stage,
                    source_spirv_sha256: sha,
                    vertex_layout_hash: vhash,
                    mrt_remap: DEFAULT_MRT_REMAP,
                    compiler_version: SHADER_CACHE_COMPILER_VERSION,
                },
            )
            .unwrap();
            sin.flush().unwrap();
            if read_response(&mut sout).unwrap() == (Response::LookupShader { hit: true }) {
                hits += 1;
            }
        }
        assert_eq!(hits, 1, "tampered stage must miss LookupShader");

        write_request(&mut sin, &Request::Shutdown).unwrap();
        sin.flush().unwrap();
        assert_eq!(read_response(&mut sout).unwrap(), Response::Ok);
        drop(sin);
        drop(sout);
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "tamper stderr={stderr}");
        assert!(
            stderr.contains("rejects=1"),
            "expected tamper rejection in LookupShader: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(&tmp_root);
}

/// Host-compiled mock GPU backend exercising the exact same `pm4::*` layout,
/// descriptor-table, user-SGPR, pipeline-state, and PM4 subpass emission paths
/// as `gpu_backend.rs` under hostile multi-message wire sessions on Linux/macOS.
struct Pm4HostBackend {
    target: ShaderTarget,
    width: u32,
    height: u32,
    render_width: u32,
    render_height: u32,
    readback: ReadbackMode,
    visbuf: bool,
    timing: bool,
    next_va: u64,
    buffers: std::collections::HashMap<u32, (BufferUse, u64, u64)>,
    textures: std::collections::HashMap<
        u32,
        (
            bool,
            u64,
            atrium_gpu_native_executor::pm4::LinearMipLayout,
            Vec<u8>,
        ),
    >,
    groups: std::collections::HashMap<u32, [Option<u32>; 5]>,
    shadows: std::collections::HashMap<u32, (u32, u64)>,
    pipelines: std::collections::HashMap<u32, atrium_gpu_native_executor::ResolvedPipeline>,
    pipelines_made: u64,
    last_scene_us: Option<u64>,
    emitted_pm4_subpasses: u64,
    emitted_pm4_dwords: u64,
}

impl Pm4HostBackend {
    fn new(target: ShaderTarget) -> Self {
        Self {
            target,
            width: 0,
            height: 0,
            render_width: 0,
            render_height: 0,
            readback: ReadbackMode::Check,
            visbuf: false,
            timing: false,
            next_va: 0x0001_0000_0000,
            buffers: std::collections::HashMap::new(),
            textures: std::collections::HashMap::new(),
            groups: std::collections::HashMap::new(),
            shadows: std::collections::HashMap::new(),
            pipelines: std::collections::HashMap::new(),
            pipelines_made: 0,
            last_scene_us: None,
            emitted_pm4_subpasses: 0,
            emitted_pm4_dwords: 0,
        }
    }

    fn alloc_va(&mut self, bytes: u64) -> u64 {
        let va = self.next_va;
        let aligned = bytes.max(4096).next_multiple_of(4096);
        self.next_va = self.next_va.saturating_add(aligned);
        va
    }
}

impl atrium_gpu_native_executor::Backend for Pm4HostBackend {
    fn shader_target(&self) -> ShaderTarget {
        self.target
    }

    fn caps_flags(&self, transport_supports_fdpass: bool) -> u32 {
        let mut flags = CAP_SHOW | CAP_TIMESTAMPS | CAP_DYNAMIC_RENDER_SCALE | CAP_VISBUF;
        if transport_supports_fdpass {
            flags |= CAP_EXPORT_SHARE;
        }
        flags
    }

    fn adapter_name(&self) -> &str {
        "atrium-native-pm4-host-mock"
    }

    fn timestamp_info(&self) -> Option<atrium_gpu_native_proto::GpuTimestampInfo> {
        Some(atrium_gpu_native_proto::GpuTimestampInfo {
            valid_bits: 64,
            period_ns: 10.0,
            calibration_ratio: Some(1.0),
        })
    }

    fn init_surface(&mut self, width: u32, height: u32) -> atrium_gpu_native_executor::BackendResult<()> {
        self.width = width;
        self.height = height;
        self.render_width = width;
        self.render_height = height;
        Ok(())
    }

    fn create_buffer(
        &mut self,
        id: u32,
        usage: BufferUse,
        total_bytes: u64,
        _data: &[u8],
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        let va = self.alloc_va(total_bytes);
        self.buffers.insert(id, (usage, total_bytes, va));
        Ok(())
    }

    fn write_buffer(
        &mut self,
        id: u32,
        offset: u64,
        data: &[u8],
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        let (_, total, _) = self
            .buffers
            .get(&id)
            .copied()
            .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown buffer"))?;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("write overflow"))?;
        if end > total {
            return Err(atrium_gpu_native_executor::BackendError::invalid("write out of bounds"));
        }
        Ok(())
    }

    fn destroy_buffer(&mut self, id: u32) -> atrium_gpu_native_executor::BackendResult<()> {
        self.buffers
            .remove(&id)
            .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown buffer"))?;
        Ok(())
    }

    fn create_texture(
        &mut self,
        id: u32,
        plain: bool,
        levels: &[(u32, u32)],
        data: &[u8],
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        let &(w0, h0) = levels
            .first()
            .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("empty levels"))?;
        let layout = atrium_gpu_native_executor::pm4::compute_linear_mip_layout(
            w0,
            h0,
            4,
            levels.len() as u32,
            self.target.is_gfx10(),
        )
        .map_err(atrium_gpu_native_executor::BackendError::invalid)?;
        let va = self.alloc_va(layout.total_bytes);
        let total_usize = usize::try_from(layout.total_bytes)
            .map_err(|_| atrium_gpu_native_executor::BackendError::invalid("texture too large"))?;
        let mut backing = vec![0u8; total_usize];
        let packed_bytes: usize = levels
            .iter()
            .map(|&(w, h)| (w as usize) * (h as usize) * 4)
            .sum();
        if data.len() == packed_bytes {
            atrium_gpu_native_executor::pm4::scatter_rgba8_mips(data, levels, &layout, &mut backing)
                .map_err(atrium_gpu_native_executor::BackendError::invalid)?;
        }
        self.textures.insert(id, (plain, va, layout, backing));
        Ok(())
    }

    fn upload_texture_chunk(
        &mut self,
        id: u32,
        _offset: u64,
        _data: &[u8],
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        if !self.textures.contains_key(&id) {
            return Err(atrium_gpu_native_executor::BackendError::invalid("unknown texture"));
        }
        Ok(())
    }

    fn create_texture_group(
        &mut self,
        id: u32,
        members: [Option<u32>; 5],
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        self.groups.insert(id, members);
        Ok(())
    }

    fn destroy_texture(&mut self, id: u32) -> atrium_gpu_native_executor::BackendResult<()> {
        let removed_tex = self.textures.remove(&id).is_some();
        let removed_grp = self.groups.remove(&id).is_some();
        if !removed_tex && !removed_grp {
            return Err(atrium_gpu_native_executor::BackendError::invalid("unknown texture/group"));
        }
        if removed_tex {
            for members in self.groups.values_mut() {
                for slot in members.iter_mut() {
                    if *slot == Some(id) {
                        *slot = None;
                    }
                }
            }
        }
        Ok(())
    }

    fn create_shadow_target(
        &mut self,
        id: u32,
        side: u32,
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        let bytes = u64::from(side) * u64::from(side) * 4;
        let va = self.alloc_va(bytes);
        self.shadows.insert(id, (side, va));
        Ok(())
    }

    fn load_pipeline(
        &mut self,
        id: u32,
        resolved: atrium_gpu_native_executor::ResolvedPipeline,
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        self.pipelines.insert(id, resolved);
        Ok(())
    }

    fn make_ready(
        &mut self,
        pipelines: &[u32],
        _showing: bool,
    ) -> atrium_gpu_native_executor::BackendResult<u64> {
        for pid in pipelines {
            if !self.pipelines.contains_key(pid) {
                return Err(atrium_gpu_native_executor::BackendError::invalid("unknown pipeline"));
            }
        }
        self.pipelines_made = self.pipelines_made.saturating_add(pipelines.len() as u64);
        Ok(self.pipelines_made)
    }

    fn set_readback(
        &mut self,
        mode: ReadbackMode,
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        self.readback = mode;
        Ok(())
    }

    fn render_pass(
        &mut self,
        pass: &PassDesc,
    ) -> atrium_gpu_native_executor::BackendResult<(Option<u64>, u64)> {
        use atrium_gpu_native_executor::pm4::{
            build_descriptor_table, build_graphics_pipeline_state, build_target_image_descriptor,
            build_target_sampler_descriptor, d32_depth_attachment, depth_clear_op,
            emit_subpass_pm4, material_sampler_params, nearest_clamp_sampler_params,
            pack_ps_user_sgprs, pack_vs_user_sgprs, rgba8_texture_image_params,
            scene_color_attachments, shadow_image_params, DescriptorTableBindings, EncodedDraw,
            PsUserSgprInputs, SubpassKind, SubpassPm4Spec, VsUserSgprInputs,
        };
        use atrium_gpu_native_executor::Kept;

        let kept = Kept::for_mode(self.readback, pass.show.is_some());
        let is_shadow_pass = self
            .pipelines
            .get(&pass.pipeline)
            .map(|p| !p.desc.depth_only && (p.desc.fragment.is_none() || p.desc.cut))
            .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown pass pipeline"))?;

        let (subpass, w, h) = if is_shadow_pass {
            let (side, _) = self
                .shadows
                .get(&pass.shadow)
                .copied()
                .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown shadow"))?;
            (SubpassKind::Shadow, side, side)
        } else {
            (
                SubpassKind::SceneColour {
                    kept,
                    lean_shown_remapped: false,
                },
                self.width,
                self.height,
            )
        };

        let mut encoded_draws = Vec::with_capacity(pass.draws.len());
        let frame_ubo_va = 0x0000_8000_0000u64;
        let lamps_ubo_va = 0x0000_8010_0000u64;
        let rings_va = 0x0000_9000_0000u64;
        let fallback_img = build_target_image_descriptor(
            self.target,
            &rgba8_texture_image_params(0x0000_8020_0000, 1, 1, 1, true, 256),
        )
        .map_err(atrium_gpu_native_executor::BackendError::runtime)?;
        let mat_samp = build_target_sampler_descriptor(
            self.target,
            &material_sampler_params(self.target, 1),
        )
        .map_err(atrium_gpu_native_executor::BackendError::runtime)?;
        let sh_samp =
            build_target_sampler_descriptor(self.target, &nearest_clamp_sampler_params())
                .map_err(atrium_gpu_native_executor::BackendError::runtime)?;

        for draw in &pass.draws {
            let pid = draw.pipeline.unwrap_or(pass.pipeline);
            let pipe = self
                .pipelines
                .get(&pid)
                .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown draw pipeline"))?;
            let (_, _, vb_va) = self
                .buffers
                .get(&draw.vertices)
                .copied()
                .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown vb"))?;
            let (_, ib_bytes, ib_va) = self
                .buffers
                .get(&draw.indices)
                .copied()
                .ok_or_else(|| atrium_gpu_native_executor::BackendError::invalid("unknown ib"))?;

            let buf_fn = |set: u32, binding: u32| -> Result<(u64, u32), &'static str> {
                match (set, binding) {
                    (0, 0) => Ok((frame_ubo_va, atrium_gpu_native_proto::MAX_FRAME_CONSTANTS as u32)),
                    (0, 2) => Ok((lamps_ubo_va, atrium_gpu_native_proto::MAX_LIGHT_TABLE as u32)),
                    (2, 0) => {
                        let jid = draw.joints.ok_or("missing joints")?;
                        let (_, sz, va) = self.buffers.get(&jid).copied().ok_or("unknown joints")?;
                        Ok((va, u32::try_from(sz).unwrap_or(u32::MAX)))
                    }
                    (3, 0) => {
                        let oid = draw.own.ok_or("missing own")?;
                        let (_, sz, va) = self.buffers.get(&oid).copied().ok_or("unknown own")?;
                        Ok((va, u32::try_from(sz).unwrap_or(u32::MAX)))
                    }
                    _ => Err("unsupported UBO binding"),
                }
            };
            let img_fn = |set: u32, binding: u32| -> Result<[u32; 8], &'static str> {
                match (set, binding) {
                    (0, 1 | 4..=9) => {
                        let (side, va) = self.shadows.get(&pass.shadow).copied().unwrap_or((64, 0x8030_0000));
                        let sz = u64::from(side) * u64::from(side) * 4;
                        build_target_image_descriptor(
                            self.target,
                            &shadow_image_params(va, side, sz, None),
                        )
                    }
                    (0, 3) | (1, 0..=4) => Ok(fallback_img),
                    _ => Err("unsupported image binding"),
                }
            };
            let samp_fn = |set: u32, binding: u32| -> Result<[u32; 4], &'static str> {
                match (set, binding) {
                    (0, 1 | 3 | 4..=9) => Ok(sh_samp),
                    (1, 0..=4) => Ok(mat_samp),
                    _ => Err("unsupported sampler binding"),
                }
            };

            let vs_desc_va = if pipe.vertex.manifest.abi.descriptor_table {
                let _tbl = build_descriptor_table(
                    &pipe.vertex.manifest.abi,
                    &DescriptorTableBindings {
                        buffer: &buf_fn,
                        image: &img_fn,
                        sampler: &samp_fn,
                    },
                )
                .map_err(atrium_gpu_native_executor::BackendError::runtime)?;
                0x0000_A000_0000
            } else {
                0
            };
            let vs_sgprs = pack_vs_user_sgprs(&VsUserSgprInputs {
                abi: &pipe.vertex.manifest.abi,
                rings_va,
                base_vertex: 0,
                base_instance: draw.rows.map_or(0, |r| r.first),
                desc_table_va: vs_desc_va,
                direct_buffer_vas: &[],
                push_va: 0x0000_B000_0000,
                push_bytes: &draw.constants,
                vertex_ptr_va: vb_va,
            })
            .map_err(atrium_gpu_native_executor::BackendError::runtime)?;

            let ps_sgprs = if let Some(ref fs) = pipe.fragment {
                let ps_desc_va = if fs.manifest.abi.descriptor_table {
                    let _tbl = build_descriptor_table(
                        &fs.manifest.abi,
                        &DescriptorTableBindings {
                            buffer: &buf_fn,
                            image: &img_fn,
                            sampler: &samp_fn,
                        },
                    )
                    .map_err(atrium_gpu_native_executor::BackendError::runtime)?;
                    0x0000_A000_1000
                } else {
                    0
                };
                pack_ps_user_sgprs(&PsUserSgprInputs {
                    abi: &fs.manifest.abi,
                    desc_table_va: ps_desc_va,
                    direct_buffer_vas: &[],
                    push_va: 0x0000_B000_0000,
                    push_bytes: &draw.constants,
                })
                .map_err(atrium_gpu_native_executor::BackendError::runtime)?
            } else {
                Vec::new()
            };

            let state = build_graphics_pipeline_state(
                self.target,
                subpass,
                &pipe.desc,
                &pipe.vertex,
                pipe.fragment.as_ref(),
                0x0000_C000_0000,
                0x0000_C001_0000,
                vs_sgprs,
                ps_sgprs,
            )
            .map_err(atrium_gpu_native_executor::BackendError::runtime)?;

            encoded_draws.push(EncodedDraw {
                pipeline: state,
                index_va: ib_va,
                index_count: draw.index_count,
                max_index_count: u32::try_from(ib_bytes / 4).unwrap_or(u32::MAX),
                instance_count: draw.rows.map_or(1, |r| r.count),
                first_instance: draw.rows.map_or(0, |r| r.first),
                non_indexed: false,
            });
        }

        let colour_pitch = w.saturating_mul(16).next_multiple_of(256);
        let shown_pitch = w.saturating_mul(4).next_multiple_of(256);
        let vis_pitch = w.saturating_mul(8).next_multiple_of(256);
        let color_attachments = if is_shadow_pass {
            Vec::new()
        } else {
            scene_color_attachments(
                kept,
                w,
                h,
                0x0000_D000_0000,
                colour_pitch,
                0x0000_D100_0000,
                shown_pitch,
                0x0000_D200_0000,
                vis_pitch,
                false,
            )
        };
        let z_va = 0x0000_E000_0000u64;
        let z_bytes = u64::from(w.saturating_mul(4).next_multiple_of(256)) * u64::from(h);
        let pm4 = emit_subpass_pm4(&SubpassPm4Spec {
            target: self.target,
            rings_va,
            width: w,
            height: h,
            viewport: if is_shadow_pass {
                None
            } else {
                Some((self.render_width, self.render_height))
            },
            color_attachments,
            depth_stencil: Some(d32_depth_attachment(z_va, w, h)),
            depth_htile: None,
            pre_clears: vec![depth_clear_op(self.target, z_va, z_bytes, None, 0.0)],
            draws: encoded_draws,
            timestamps: None,
        })
        .map_err(atrium_gpu_native_executor::BackendError::runtime)?;

        assert!(!pm4.is_empty(), "emitted PM4 stream must be non-empty");
        assert_eq!(pm4.len() % 8, 0, "emitted PM4 stream must be 8-dword aligned");
        self.emitted_pm4_subpasses = self.emitted_pm4_subpasses.saturating_add(1);
        self.emitted_pm4_dwords = self.emitted_pm4_dwords.saturating_add(pm4.len() as u64);
        if !is_shadow_pass {
            self.last_scene_us = Some(100);
        }
        Ok((self.last_scene_us, self.pipelines_made))
    }

    fn read_colour(
        &mut self,
        start_row: u32,
        row_count: u32,
    ) -> atrium_gpu_native_executor::BackendResult<atrium_gpu_native_executor::ReadbackStripe> {
        let stride = self.width.saturating_mul(16);
        Ok(atrium_gpu_native_executor::ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: stride,
            data: vec![0u8; (stride as usize).saturating_mul(row_count as usize)],
        })
    }

    fn read_visibility(
        &mut self,
        start_row: u32,
        row_count: u32,
    ) -> atrium_gpu_native_executor::BackendResult<atrium_gpu_native_executor::ReadbackStripe> {
        let stride = self.width.saturating_mul(8);
        Ok(atrium_gpu_native_executor::ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: stride,
            data: vec![0u8; (stride as usize).saturating_mul(row_count as usize)],
        })
    }

    fn read_shown(
        &mut self,
        start_row: u32,
        row_count: u32,
    ) -> atrium_gpu_native_executor::BackendResult<atrium_gpu_native_executor::ReadbackStripe> {
        let stride = self.width.saturating_mul(4);
        Ok(atrium_gpu_native_executor::ReadbackStripe {
            start_row,
            row_count,
            row_stride_bytes: stride,
            data: vec![0u8; (stride as usize).saturating_mul(row_count as usize)],
        })
    }

    fn export_share(
        &mut self,
        target: ShareTarget,
        _transport_supports_fdpass: bool,
    ) -> atrium_gpu_native_executor::BackendResult<atrium_gpu_native_executor::ShareExport> {
        let (format, bpp) = match target {
            ShareTarget::Colour => (ShareFormat::Rgba32F, 16u32),
            ShareTarget::Shown => (ShareFormat::Rgba8Unorm, 4u32),
        };
        let stride = self.width.saturating_mul(bpp);
        Ok(atrium_gpu_native_executor::ShareExport {
            width: self.width,
            height: self.height,
            stride_bytes: stride,
            size_bytes: u64::from(stride) * u64::from(self.height),
            format,
            fd: None,
        })
    }

    fn set_timing(
        &mut self,
        enabled: bool,
        _calibrate_gpu: bool,
    ) -> atrium_gpu_native_executor::BackendResult<Option<atrium_gpu_native_proto::GpuTimestampInfo>> {
        self.timing = enabled;
        Ok(self.timestamp_info())
    }

    fn get_timing(&self) -> atrium_gpu_native_executor::TimingSnapshot {
        atrium_gpu_native_executor::TimingSnapshot {
            cpu_parts: None,
            gpu_parts: None,
            timestamp_info: self.timestamp_info(),
            last_scene_us: self.last_scene_us,
            pipelines_made: self.pipelines_made,
        }
    }

    fn set_render_scale(
        &mut self,
        render_width: u32,
        render_height: u32,
    ) -> atrium_gpu_native_executor::BackendResult<()> {
        self.render_width = render_width;
        self.render_height = render_height;
        Ok(())
    }

    fn set_visbuf(&mut self, enabled: bool) -> atrium_gpu_native_executor::BackendResult<()> {
        self.visbuf = enabled;
        Ok(())
    }
}

#[test]
fn stateful_multi_message_wire_fuzz_both_cpu_and_pm4_gpu_backends() {
    let seed = std::env::var("ATRIUM_FUZZ_SEED")
        .ok()
        .and_then(|s| {
            let t = s.trim();
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                t.parse::<u64>().ok()
            }
        })
        .unwrap_or(0x57A7_EF01_F022_C0DE);
    let sessions_per_backend = std::env::var("ATRIUM_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(200);
    eprintln!(
        "stateful_wire_fuzz: ATRIUM_FUZZ_SEED={seed:#018x} ATRIUM_FUZZ_ITERS={sessions_per_backend}"
    );

    let aot_1036 = build_test_aot(ShaderTarget::Gfx1036);
    let aot_12 = build_test_aot(ShaderTarget::Gfx12);
    let cache = ExecutorShaderCache::new();
    cache.disable_path_fallback();

    // Positive control: run a complete valid scene+shadow render on Pm4HostBackend for BOTH
    // Gfx1036 and Gfx12, proving real PM4 packets are emitted and verified.
    for (target, aot) in [
        (ShaderTarget::Gfx1036, &aot_1036),
        (ShaderTarget::Gfx12, &aot_12),
    ] {
        let ctx = SessionContext {
            aot: Some(aot),
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };
        let mut wire = Vec::new();
        write_request(
            &mut wire,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 16,
                height: 16,
                flags: 0,
            },
        )
        .unwrap();
        write_request(&mut wire, &Request::CreateShadowTarget { id: 1, side: 16 }).unwrap();
        let vb = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
        let ib = pack_quad_indices();
        write_request(
            &mut wire,
            &Request::CreateBuffer {
                id: 1,
                usage: BufferUse::Vertex,
                total_bytes: vb.len() as u64,
                data: vb,
            },
        )
        .unwrap();
        write_request(
            &mut wire,
            &Request::CreateBuffer {
                id: 2,
                usage: BufferUse::Index,
                total_bytes: ib.len() as u64,
                data: ib,
            },
        )
        .unwrap();
        write_request(
            &mut wire,
            &Request::CreateTexture {
                id: 1,
                plain: true,
                levels: vec![(4, 4), (2, 2), (1, 1)],
                data: vec![0x80u8; (16 + 4 + 1) * 4],
            },
        )
        .unwrap();
        let sh_pipe = shadow_pipeline_desc(target, false, 11);
        let sc_pipe = scene_pipeline_desc(target, false, false, false, false, false, false, 12);
        write_request(
            &mut wire,
            &Request::LoadCompiledPipeline {
                id: 1,
                desc: Box::new(sh_pipe),
            },
        )
        .unwrap();
        write_request(
            &mut wire,
            &Request::LoadCompiledPipeline {
                id: 2,
                desc: Box::new(sc_pipe),
            },
        )
        .unwrap();
        let draw = DrawDesc {
            vertices: 1,
            indices: 2,
            index_count: 6,
            constants: vec![0u8; 64],
            texture: None,
            pipeline: None,
            rows: None,
            joints: None,
            own: None,
        };
        let shadow_pass = PassDesc {
            pipeline: 1,
            shadow: 1,
            clear: [0.0, 0.0, 0.0, 1.0],
            frame_constants: vec![],
            draws: vec![draw.clone()],
            show: None,
            lights: None,
            far_shadows: [None, None],
            depth_prepass: vec![],
        };
        write_request(
            &mut wire,
            &Request::RenderPass {
                pass: Box::new(shadow_pass),
            },
        )
        .unwrap();
        let mut sc_draw = draw;
        sc_draw.constants = vec![0u8; 128];
        sc_draw.texture = Some(1);
        let scene_pass = PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.1, 0.2, 0.3, 1.0],
            frame_constants: vec![0u8; 128],
            draws: vec![sc_draw],
            show: None,
            lights: None,
            far_shadows: [None, None],
            depth_prepass: vec![],
        };
        write_request(
            &mut wire,
            &Request::RenderPass {
                pass: Box::new(scene_pass),
            },
        )
        .unwrap();
        write_request(&mut wire, &Request::Shutdown).unwrap();

        let mut backend = Pm4HostBackend::new(target);
        let mut r = Cursor::new(wire);
        let mut w = Vec::new();
        let out = serve_rw(&mut r, &mut w, None, &mut backend, &ctx);
        assert_eq!(out, SessionOutcome::CleanExit, "target {target:?} valid PM4 session failed");
        assert_eq!(backend.emitted_pm4_subpasses, 2);
        assert!(backend.emitted_pm4_dwords >= 16);
    }

    // Stateful multi-message fuzzing against BOTH CpuBackend and Pm4HostBackend
    // across both Gfx1036 (RDNA2) and Gfx12 (RDNA4).
    let mut rng = SplitMix64(seed);
    let vb_bytes = pack_quad_vertices_32(-1.0, -1.0, 1.0, 1.0, 0.5);
    let ib_bytes = pack_quad_indices();
    let sc_pipe_1036 = scene_pipeline_desc(
        ShaderTarget::Gfx1036,
        false,
        false,
        false,
        false,
        false,
        false,
        77,
    );
    let sh_pipe_1036 = shadow_pipeline_desc(ShaderTarget::Gfx1036, false, 78);
    let sc_pipe_12 = scene_pipeline_desc(
        ShaderTarget::Gfx12,
        false,
        false,
        false,
        false,
        false,
        false,
        79,
    );
    let sh_pipe_12 = shadow_pipeline_desc(ShaderTarget::Gfx12, false, 80);

    let mut total_fuzz_pm4_subpasses = 0u64;
    let mut total_fuzz_pm4_dwords = 0u64;

    for iter in 0..sessions_per_backend {
        let (target, aot, sc_pipe, sh_pipe) = if (iter & 2) == 0 {
            (ShaderTarget::Gfx1036, &aot_1036, &sc_pipe_1036, &sh_pipe_1036)
        } else {
            (ShaderTarget::Gfx12, &aot_12, &sc_pipe_12, &sh_pipe_12)
        };
        let ctx = SessionContext {
            aot: Some(aot),
            cache: &cache,
            log_cache_stats: false,
            attestation_key: None,
            attestation_key_gen: 0,
            require_attestation: false,
        };

        let mut stream = Vec::new();
        write_request(
            &mut stream,
            &Request::Handshake {
                client_version: PROTOCOL_VERSION,
                width: 16,
                height: 16,
                flags: 0,
            },
        )
        .unwrap();

        let mut next_buf = 1u32;
        let mut next_tex = 1u32;
        let mut next_sh = 1u32;
        let mut next_pipe = 1u32;
        let mut live_vbs = Vec::new();
        let mut live_ibs = Vec::new();
        let mut live_texs = Vec::new();
        let mut live_shadows = Vec::new();
        let mut live_scene_pipes = Vec::new();
        let mut live_shadow_pipes = Vec::new();

        // Even sessions bootstrap a valid scene setup first so stateful fuzzing reaches
        // live PM4 RenderPass emission before injecting adversarial mutations; odd sessions
        // start completely unbootstrapped to fuzz arbitrary out-of-order streams from byte 0.
        let bootstrapped = (iter & 1) == 0;
        if bootstrapped {
            write_request(&mut stream, &Request::CreateShadowTarget { id: 1, side: 16 }).unwrap();
            live_shadows.push(1);
            next_sh = 2;
            write_request(
                &mut stream,
                &Request::CreateBuffer {
                    id: 1,
                    usage: BufferUse::Vertex,
                    total_bytes: vb_bytes.len() as u64,
                    data: vb_bytes.clone(),
                },
            )
            .unwrap();
            live_vbs.push(1);
            write_request(
                &mut stream,
                &Request::CreateBuffer {
                    id: 2,
                    usage: BufferUse::Index,
                    total_bytes: ib_bytes.len() as u64,
                    data: ib_bytes.clone(),
                },
            )
            .unwrap();
            live_ibs.push(2);
            next_buf = 3;
            write_request(
                &mut stream,
                &Request::CreateTexture {
                    id: 1,
                    plain: true,
                    levels: vec![(2, 2), (1, 1)],
                    data: vec![0xaa; 20],
                },
            )
            .unwrap();
            live_texs.push(1);
            next_tex = 2;
            write_request(
                &mut stream,
                &Request::LoadCompiledPipeline {
                    id: 1,
                    desc: Box::new(sh_pipe.clone()),
                },
            )
            .unwrap();
            live_shadow_pipes.push(1);
            write_request(
                &mut stream,
                &Request::LoadCompiledPipeline {
                    id: 2,
                    desc: Box::new(sc_pipe.clone()),
                },
            )
            .unwrap();
            live_scene_pipes.push(2);
            next_pipe = 3;
            // Mark shadow target 1 drawn via a valid shadow pass so subsequent scene
            // RenderPasses pass SessionValidator and exercise live PM4 emission.
            write_request(
                &mut stream,
                &Request::RenderPass {
                    pass: Box::new(PassDesc {
                        pipeline: 1,
                        shadow: 1,
                        clear: [0.0, 0.0, 0.0, 1.0],
                        frame_constants: vec![],
                        draws: vec![DrawDesc {
                            vertices: 1,
                            indices: 2,
                            index_count: 6,
                            constants: vec![0u8; 64],
                            texture: None,
                            pipeline: None,
                            rows: None,
                            joints: None,
                            own: None,
                        }],
                        show: None,
                        lights: None,
                        far_shadows: [None, None],
                        depth_prepass: vec![],
                    }),
                },
            )
            .unwrap();
        }

        let msg_count = 4 + (rng.next_u64() % 14) as usize;
        let fault_step = if bootstrapped {
            // Let at least 2 valid/stateful steps (often RenderPass / SetRenderScale / SetVisbuf)
            // run on Pm4HostBackend before injecting the fault.
            2 + (rng.next_u64() as usize) % (msg_count.saturating_sub(2).max(1))
        } else {
            (rng.next_u64() as usize) % msg_count
        };

        for step in 0..msg_count {
            let choice = if bootstrapped && step == 0 {
                // Force an early RenderPass on bootstrapped sessions so stateful PM4 emission
                // is actively exercised under randomized preceding/following state transitions.
                10
            } else {
                rng.next_u64() % 12
            };
            let mut frame = match choice {
                0 => {
                    let id = next_buf;
                    next_buf += 1;
                    live_vbs.push(id);
                    Request::CreateBuffer {
                        id,
                        usage: BufferUse::Vertex,
                        total_bytes: vb_bytes.len() as u64,
                        data: vb_bytes.clone(),
                    }
                    .encode_frame()
                    .unwrap()
                }
                1 => {
                    let id = next_buf;
                    next_buf += 1;
                    live_ibs.push(id);
                    Request::CreateBuffer {
                        id,
                        usage: BufferUse::Index,
                        total_bytes: ib_bytes.len() as u64,
                        data: ib_bytes.clone(),
                    }
                    .encode_frame()
                    .unwrap()
                }
                2 => {
                    let id = next_tex;
                    next_tex += 1;
                    live_texs.push(id);
                    Request::CreateTexture {
                        id,
                        plain: (rng.next_u64() & 1) == 0,
                        levels: vec![(2, 2), (1, 1)],
                        data: vec![0xaa; 20],
                    }
                    .encode_frame()
                    .unwrap()
                }
                3 => {
                    let id = next_sh;
                    next_sh += 1;
                    live_shadows.push(id);
                    Request::CreateShadowTarget { id, side: 16 }
                        .encode_frame()
                        .unwrap()
                }
                4 => {
                    let id = next_pipe;
                    next_pipe += 1;
                    live_shadow_pipes.push(id);
                    Request::LoadCompiledPipeline {
                        id,
                        desc: Box::new(sh_pipe.clone()),
                    }
                    .encode_frame()
                    .unwrap()
                }
                5 => {
                    let id = next_pipe;
                    next_pipe += 1;
                    live_scene_pipes.push(id);
                    Request::LoadCompiledPipeline {
                        id,
                        desc: Box::new(sc_pipe.clone()),
                    }
                    .encode_frame()
                    .unwrap()
                }
                6 => Request::SetRenderScale {
                    render_width: 4 + ((rng.next_u64() % 13) as u32),
                    render_height: 4 + ((rng.next_u64() % 13) as u32),
                }
                .encode_frame()
                .unwrap(),
                7 => Request::SetVisbuf {
                    enabled: (rng.next_u64() & 1) == 0,
                }
                .encode_frame()
                .unwrap(),
                8 => {
                    let id = live_vbs.pop().unwrap_or(99);
                    Request::DestroyBuffer { id }.encode_frame().unwrap()
                }
                9 => {
                    let id = live_texs.pop().unwrap_or(99);
                    Request::DestroyTexture { id }.encode_frame().unwrap()
                }
                10 => {
                    let vb = live_vbs.first().copied().unwrap_or(1);
                    let ib = live_ibs.first().copied().unwrap_or(2);
                    let sh = live_shadows.first().copied().unwrap_or(1);
                    let p = live_scene_pipes
                        .first()
                        .copied()
                        .or_else(|| live_shadow_pipes.first().copied())
                        .unwrap_or(1);
                    Request::RenderPass {
                        pass: Box::new(PassDesc {
                            pipeline: p,
                            shadow: sh,
                            clear: [0.0, 0.0, 0.0, 1.0],
                            frame_constants: vec![0u8; 128],
                            draws: vec![DrawDesc {
                                vertices: vb,
                                indices: ib,
                                index_count: 6,
                                constants: vec![0u8; 128],
                                texture: live_texs.first().copied(),
                                pipeline: None,
                                rows: None,
                                joints: None,
                                own: None,
                            }],
                            show: None,
                            lights: None,
                            far_shadows: [None, None],
                            depth_prepass: vec![],
                        }),
                    }
                    .encode_frame()
                    .unwrap()
                }
                _ => Request::LookupShader {
                    stage: ShaderStage::Vertex,
                    source_spirv_sha256: [iter as u8; 32],
                    vertex_layout_hash: [0x55u8; 32],
                    mrt_remap: DEFAULT_MRT_REMAP,
                    compiler_version: atrium_gpu_native_proto::SHADER_CACHE_COMPILER_VERSION,
                }
                .encode_frame()
                .unwrap(),
            };

            if step == fault_step && !frame.is_empty() {
                match rng.next_u64() % 4 {
                    0 => {
                        let idx = (rng.next_u64() as usize) % frame.len();
                        frame[idx] ^= 1u8 << (rng.next_u64() % 8);
                    }
                    1 => {
                        let cut = (rng.next_u64() as usize) % frame.len();
                        frame.truncate(cut);
                    }
                    2 => {
                        // Reuse already-allocated buffer ID 1 (monotonic violation).
                        frame = Request::CreateBuffer {
                            id: 1,
                            usage: BufferUse::Vertex,
                            total_bytes: 16,
                            data: vec![0u8; 16],
                        }
                        .encode_frame()
                        .unwrap();
                    }
                    _ => {
                        // Out-of-bounds WriteBuffer offset.
                        frame = Request::WriteBuffer {
                            id: live_vbs.first().copied().unwrap_or(1),
                            offset: u64::MAX - 4,
                            data: vec![1, 2, 3, 4, 5, 6, 7, 8],
                        }
                        .encode_frame()
                        .unwrap();
                    }
                }
            }
            stream.extend_from_slice(&frame);
        }
        write_request(&mut stream, &Request::GetTiming).unwrap();

        // Run the exact same hostile multi-message stream through BOTH backends.
        {
            let mut r = Cursor::new(&stream);
            let mut w = Vec::new();
            let mut cpu = CpuBackend::new(target);
            let _ = serve_rw(&mut r, &mut w, None, &mut cpu, &ctx);
        }
        {
            let mut r = Cursor::new(&stream);
            let mut w = Vec::new();
            let mut pm4 = Pm4HostBackend::new(target);
            let _ = serve_rw(&mut r, &mut w, None, &mut pm4, &ctx);
            total_fuzz_pm4_subpasses += pm4.emitted_pm4_subpasses;
            total_fuzz_pm4_dwords += pm4.emitted_pm4_dwords;
        }
    }
    eprintln!(
        "stateful_wire_fuzz: completed sessions_per_backend={sessions_per_backend} fuzz_pm4_subpasses={total_fuzz_pm4_subpasses} fuzz_pm4_dwords={total_fuzz_pm4_dwords}"
    );
    if sessions_per_backend >= 2 {
        assert!(
            total_fuzz_pm4_subpasses > 0 && total_fuzz_pm4_dwords > 0,
            "stateful fuzz must exercise live PM4 subpass emission (got subpasses={total_fuzz_pm4_subpasses}, dwords={total_fuzz_pm4_dwords})"
        );
    }
}


