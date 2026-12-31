//! Hostile-input protocol fuzzing (>= 100,000 deterministic mutations),
//! strict state-machine violation tests, shader/AOT validation tests, and
//! multi-threaded SHM copy-first tests for `atrium-gpu-native-proto`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;

use atrium_gpu_native_proto::{
    compute_code_sha256, copy_from_shm, copy_from_shm_ptr, decode_compile_request,
    decode_compile_response, decode_header, encode_compile_request, encode_compile_response,
    hmac_sha256, read_compile_request, read_compile_response, spirv_words_sha256,
    vertex_attrs_for_pipeline, vertex_format, vertex_layout_hash, AotArchive, AotCatalogEntry,
    AotEntry, BlendMode, BufferUse, CompileRequest, CompileResponse, CompiledShader, DescArrayDecl,
    DescArrayKind, DrawDesc, GpuParts, GpuTimestampInfo, LightsDesc, PassDesc, PipelineCreateDesc,
    ProtoError, QualityBias, ReadbackMode, Request, Response, RowsDesc, SessionValidator,
    ShaderAbi, ShaderManifest, ShaderRef, ShaderStage, ShaderTarget, ShareFormat, ShareTarget,
    SystemShaderId, TargetBudget, ThermalTier, ValidatorConfig, VaryingInterp, VertexAttrDesc,
    AOT_MAGIC, AOT_VERSION, ATTESTATION_KEY_BYTES, ATTESTATION_MAC_BYTES, CAP_CPU_BACKEND,
    CAP_EXPORT_SHARE, CAP_SHOW, CAP_TIMESTAMPS, COMPILE_IPC_MAGIC, COMPILE_IPC_VERSION,
    DEFAULT_MRT_REMAP, FRAME_HEADER_BYTES, JOINTS_BLOCK, MAX_FRAME_BYTES, OWN_BYTES,
    PROTOCOL_MAGIC, PROTOCOL_VERSION, ROW_BYTES,
};
use sha2::{Digest, Sha256};

/// Deterministic SplitMix64 PRNG (zero external dev-dependencies).
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            0
        } else {
            (self.next_u64() as usize) % upper
        }
    }

    fn next_u8(&mut self) -> u8 {
        self.next_u64() as u8
    }
}

fn make_valid_vs(target: ShaderTarget, rows: bool, skin: Option<u32>) -> CompiledShader {
    let stride = if skin.is_some() { 40 } else { 32 };
    let attrs = vertex_attrs_for_pipeline(stride, Some(12), Some(20), rows, skin).unwrap();
    let code = vec![0xbf81_0000u32, 0xbf80_0000u32, 0x0000_0000u32];
    let code_sha256 = compute_code_sha256(&code);
    let spirv_sha = spirv_words_sha256(&[0x0723_0203, 0x0001_0000, 1, 2, 3]);
    let abi = ShaderAbi {
        stage: ShaderStage::Vertex,
        buffers: if skin.is_some() { vec![(2, 0)] } else { vec![] },
        images: vec![],
        samplers: vec![],
        accel_structs: vec![],
        descriptor_arrays: vec![],
        push: true,
        inline_push_dwords: 0,
        num_workgroups: false,
        draw_index: false,
        view_index: false,
        descriptor_table: false,
        buffer_sizes: false,
        vertex_buffer_sizes: false,
        vs_params: 2,
        gs_prim_export: false,
        gfx10: target.is_gfx10(),
        vertex_attributes: attrs,
    };
    let manifest = ShaderManifest {
        target,
        stage: ShaderStage::Vertex,
        code_len_dwords: code.len() as u32,
        code_sha256,
        source_spirv_sha256: spirv_sha,
        mrt_remap: DEFAULT_MRT_REMAP,
        vgprs: 16,
        sgprs: 24,
        lds_bytes: 0,
        scratch_dwords: 0,
        local_size: [1, 1, 1],
        uses_barrier: false,
        wave64_safe: false,
        ps_input_ena: 0,
        exports: vec![(12, 0x0f), (32, 0x0f), (33, 0x0f)],
        vs_params: vec![0, 1],
        ps_inputs: vec![],
        ps_primitive_id: false,
        gs_prim_export: false,
        ps_uses_kill: false,
        ps_early_fragment_tests: false,
        ps_writes_depth: false,
        ps_writes_sample_mask: false,
        ps_writes_memory: false,
        ps_f32_output_mask: 0,
        ps_col_export_comps: [0; 4],
        abi,
    };
    let cs = CompiledShader {
        manifest,
        code,
        attestation_mac: [0u8; 32],
    };
    cs.validate(Some(target)).expect("valid VS fixture");
    cs
}

fn make_valid_fs(target: ShaderTarget, mrt_remap: [u8; 4], kill: bool) -> CompiledShader {
    let code = vec![0xbf81_0000u32, 0x7e00_0280u32];
    let code_sha256 = compute_code_sha256(&code);
    let spirv_sha = spirv_words_sha256(&[0x0723_0203, 0x0001_0000, 9, 8, 7]);
    let abi = ShaderAbi {
        stage: ShaderStage::Fragment,
        buffers: vec![(0, 0)],
        images: vec![(1, 0)],
        samplers: vec![(1, 0)],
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
        vs_params: 0,
        gs_prim_export: false,
        gfx10: target.is_gfx10(),
        vertex_attributes: vec![],
    };
    let manifest = ShaderManifest {
        target,
        stage: ShaderStage::Fragment,
        code_len_dwords: code.len() as u32,
        code_sha256,
        source_spirv_sha256: spirv_sha,
        mrt_remap,
        vgprs: 32,
        sgprs: 32,
        lds_bytes: 0,
        scratch_dwords: 0,
        local_size: [1, 1, 1],
        uses_barrier: false,
        wave64_safe: !target.is_gfx10(),
        ps_input_ena: 1 << 1,
        exports: vec![(0, 0x0f)],
        vs_params: vec![],
        ps_inputs: vec![(0, VaryingInterp::Smooth), (1, VaryingInterp::Flat)],
        ps_primitive_id: false,
        gs_prim_export: false,
        ps_uses_kill: kill,
        ps_early_fragment_tests: false,
        ps_writes_depth: false,
        ps_writes_sample_mask: false,
        ps_writes_memory: false,
        ps_f32_output_mask: 0xfb,
        ps_col_export_comps: [4, 0, 0, 0],
        abi,
    };
    let cs = CompiledShader {
        manifest,
        code,
        attestation_mac: [0u8; 32],
    };
    cs.validate(Some(target)).expect("valid FS fixture");
    cs
}

fn make_valid_cs(target: ShaderTarget) -> CompiledShader {
    let code = vec![0xbf81_0000u32];
    let code_sha256 = compute_code_sha256(&code);
    let spirv_sha = spirv_words_sha256(&[0x0723_0203, 0x0001_0000, 42]);
    let abi = ShaderAbi {
        stage: ShaderStage::Compute,
        buffers: vec![(0, 0), (0, 1)],
        images: vec![],
        samplers: vec![],
        accel_structs: vec![],
        descriptor_arrays: vec![],
        push: false,
        inline_push_dwords: 0,
        num_workgroups: true,
        draw_index: false,
        view_index: false,
        descriptor_table: false,
        buffer_sizes: false,
        vertex_buffer_sizes: false,
        vs_params: 0,
        gs_prim_export: false,
        gfx10: target.is_gfx10(),
        vertex_attributes: vec![],
    };
    let manifest = ShaderManifest {
        target,
        stage: ShaderStage::Compute,
        code_len_dwords: 1,
        code_sha256,
        source_spirv_sha256: spirv_sha,
        mrt_remap: DEFAULT_MRT_REMAP,
        vgprs: 8,
        sgprs: 16,
        lds_bytes: 1024,
        scratch_dwords: 0,
        local_size: [8, 8, 1],
        uses_barrier: true,
        wave64_safe: true,
        ps_input_ena: 0,
        exports: vec![],
        vs_params: vec![],
        ps_inputs: vec![],
        ps_primitive_id: false,
        gs_prim_export: false,
        ps_uses_kill: false,
        ps_early_fragment_tests: false,
        ps_writes_depth: false,
        ps_writes_sample_mask: false,
        ps_writes_memory: false,
        ps_f32_output_mask: 0,
        ps_col_export_comps: [0; 4],
        abi,
    };
    let cs = CompiledShader {
        manifest,
        code,
        attestation_mac: [0u8; 32],
    };
    cs.validate(Some(target)).expect("valid CS fixture");
    cs
}

fn make_valid_aot_archive(target: ShaderTarget) -> AotArchive {
    let vs = make_valid_vs(target, false, None);
    let fs_all = make_valid_fs(target, DEFAULT_MRT_REMAP, false);
    let fs_shown = make_valid_fs(target, [0xff, 0, 0xff, 0xff], false);
    let entries = vec![
        AotEntry {
            id: SystemShaderId(1),
            name: "scene.vert".to_string(),
            source_spirv_sha256: vs.manifest.source_spirv_sha256,
            vertex_layout_hash: vertex_layout_hash(&vs.manifest.abi.vertex_attributes),
            mrt_remap: DEFAULT_MRT_REMAP,
            shader: vs,
        },
        AotEntry {
            id: SystemShaderId(2),
            name: "scene.frag".to_string(),
            source_spirv_sha256: fs_all.manifest.source_spirv_sha256,
            vertex_layout_hash: vertex_layout_hash(&[]),
            mrt_remap: DEFAULT_MRT_REMAP,
            shader: fs_all,
        },
        AotEntry {
            id: SystemShaderId(27),
            name: "scene.frag.shown".to_string(),
            source_spirv_sha256: fs_shown.manifest.source_spirv_sha256,
            vertex_layout_hash: vertex_layout_hash(&[]),
            mrt_remap: [0xff, 0, 0xff, 0xff],
            shader: fs_shown,
        },
    ];
    let arch = AotArchive { target, entries };
    arch.validate().expect("valid AOT archive fixture");
    arch
}

fn sample_requests() -> Vec<Request> {
    let vs = make_valid_vs(ShaderTarget::Gfx1036, false, None);
    let fs = make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, false);
    let draw = DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 3,
        constants: vec![0u8; 64],
        texture: Some(1),
        pipeline: Some(1),
        rows: Some(RowsDesc {
            buffer: 3,
            first: 0,
            count: 2,
        }),
        joints: Some(4),
        own: Some(5),
    };
    vec![
        Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 320,
            height: 180,
            flags: 0,
        },
        Request::CreateBuffer {
            id: 1,
            usage: BufferUse::Vertex,
            total_bytes: 96,
            data: vec![0xaa; 96],
        },
        Request::WriteBuffer {
            id: 3,
            offset: 0,
            data: vec![0xbb; ROW_BYTES as usize],
        },
        Request::DestroyBuffer { id: 1 },
        Request::CreateTexture {
            id: 1,
            plain: false,
            levels: vec![(4, 4), (2, 2), (1, 1)],
            data: vec![0xff; (16 + 4 + 1) * 4],
        },
        Request::UploadTextureChunk {
            id: 2,
            offset: 16,
            data: vec![0x11; 16],
        },
        Request::CreateTextureGroup {
            id: 3,
            members: [Some(1), Some(2), None, None, Some(1)],
        },
        Request::DestroyTexture { id: 3 },
        Request::CreateShadowTarget { id: 1, side: 512 },
        Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::Compiled(Box::new(fs))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: false,
                skin_offset: None,
                blend: Some(BlendMode::Over),
                show: false,
                own: false,
                finish: true,
                cut: false,
                depth_only: false,
                depth_equal: false,
            }),
        },
        Request::LoadCompiledPipeline {
            id: 2,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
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
        },
        Request::MakeReady {
            pipelines: vec![1, 2],
            showing: true,
        },
        Request::SetReadback {
            mode: ReadbackMode::Shown,
        },
        Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 1,
                shadow: 1,
                clear: [0.1, 0.2, 0.3, 1.0],
                frame_constants: vec![0u8; 64],
                depth_prepass: vec![draw.clone()],
                draws: vec![draw.clone()],
                show: Some(Box::new(draw)),
                lights: Some(LightsDesc {
                    table: vec![0u8; 64],
                    cells: 2,
                    shadows: [Some(1), None, None, None],
                }),
                far_shadows: [Some(1), None],
            }),
        },
        Request::ReadColour {
            start_row: 0,
            row_count: 16,
        },
        Request::ReadVisibility {
            start_row: 16,
            row_count: 16,
        },
        Request::ReadShown {
            start_row: 0,
            row_count: 32,
        },
        Request::ExportShare {
            target: ShareTarget::Shown,
        },
        Request::SetTiming {
            enabled: true,
            calibrate_gpu: true,
        },
        Request::GetTiming,
        Request::Shutdown,
    ]
}

fn sample_responses() -> Vec<Response> {
    let arch = make_valid_aot_archive(ShaderTarget::Gfx1036);
    let ts_info = GpuTimestampInfo {
        valid_bits: 64,
        period_ns: 10.0,
        calibration_ratio: Some(1.002),
    };
    let gpu_parts = GpuParts {
        shadow: (10, [100, 120, 150]),
        depth_prepass: (10, [80, 90, 110]),
        scene_colour: (10, [400, 450, 520]),
        show: (10, [30, 35, 45]),
    };
    vec![
        Response::Ok,
        Response::Handshake {
            server_version: PROTOCOL_VERSION,
            shader_target: ShaderTarget::Gfx1036,
            caps_flags: CAP_SHOW | CAP_EXPORT_SHARE | CAP_TIMESTAMPS | CAP_CPU_BACKEND,
            width: 320,
            height: 180,
            adapter_name: "Atrium Native CPU".to_string(),
            timestamp_info: Some(ts_info),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            aot_catalog: arch.catalog(),
        },
        Response::MakeReady { pipelines_made: 5 },
        Response::RenderPass {
            last_scene_us: Some(1234),
            pipelines_made: 5,
        },
        Response::ReadColour {
            start_row: 0,
            row_count: 1,
            row_stride_bytes: 64,
            data: vec![0u8; 64],
        },
        Response::ReadVisibility {
            start_row: 1,
            row_count: 1,
            row_stride_bytes: 32,
            data: vec![0u8; 32],
        },
        Response::ReadShown {
            start_row: 0,
            row_count: 2,
            row_stride_bytes: 16,
            data: vec![0u8; 32],
        },
        Response::ExportShare {
            width: 320,
            height: 180,
            stride_bytes: 1280,
            size_bytes: 1280 * 180,
            format: ShareFormat::Rgba8Unorm,
            has_fd: true,
        },
        Response::SetTiming {
            timestamp_info: Some(ts_info),
        },
        Response::GetTiming {
            cpu_parts: Some([
                (10, [1, 2, 3]),
                (10, [4, 5, 6]),
                (10, [7, 8, 9]),
                (10, [10, 11, 12]),
            ]),
            gpu_parts: Some(gpu_parts),
            timestamp_info: Some(ts_info),
            last_scene_us: Some(500),
            pipelines_made: 5,
        },
        Response::Error {
            code: 400,
            message: "bad request".to_string(),
        },
    ]
}

fn mutate_bytes(rng: &mut SplitMix64, buf: &mut Vec<u8>, corpus: &[Vec<u8>]) {
    let interesting_u32: [u32; 8] = [
        0,
        1,
        2,
        0x7fff_ffff,
        0x8000_0000,
        u32::MAX,
        MAX_FRAME_BYTES as u32,
        (MAX_FRAME_BYTES as u32) + 1,
    ];
    let ops = 1 + rng.next_usize(4);
    for _ in 0..ops {
        match rng.next_usize(7) {
            0 if !buf.is_empty() => {
                // Bit flip
                let idx = rng.next_usize(buf.len());
                buf[idx] ^= 1u8 << rng.next_usize(8);
            }
            1 if !buf.is_empty() => {
                // Byte overwrite
                let idx = rng.next_usize(buf.len());
                buf[idx] = rng.next_u8();
            }
            2 if buf.len() >= 4 => {
                // Interesting u32 injection
                let idx = rng.next_usize(buf.len() - 3);
                let val = interesting_u32[rng.next_usize(interesting_u32.len())];
                buf[idx..idx + 4].copy_from_slice(&val.to_le_bytes());
            }
            3 if !buf.is_empty() => {
                // Truncate
                let new_len = rng.next_usize(buf.len());
                buf.truncate(new_len);
            }
            4 => {
                // Append random bytes (bounded)
                let add = 1 + rng.next_usize(32);
                if buf.len() + add <= 8192 {
                    for _ in 0..add {
                        buf.push(rng.next_u8());
                    }
                }
            }
            5 if !corpus.is_empty() && !buf.is_empty() => {
                // Splice another corpus entry
                let other = &corpus[rng.next_usize(corpus.len())];
                if !other.is_empty() {
                    let cut_a = rng.next_usize(buf.len());
                    let cut_b = rng.next_usize(other.len());
                    buf.truncate(cut_a);
                    let take = (other.len() - cut_b).min(4096usize.saturating_sub(buf.len()));
                    buf.extend_from_slice(&other[cut_b..cut_b + take]);
                }
            }
            _ => {
                // Interesting byte
                let interesting_u8 = [0u8, 1, 2, 0x7f, 0x80, 0xfe, 0xff];
                if !buf.is_empty() {
                    let idx = rng.next_usize(buf.len());
                    buf[idx] = interesting_u8[rng.next_usize(interesting_u8.len())];
                }
            }
        }
    }
}

#[test]
fn all_20_requests_and_11_responses_roundtrip_and_check_eof() {
    for req in sample_requests() {
        let frame = req.encode_frame().expect("encode request");
        let decoded = Request::decode_frame(&frame).expect("decode request");
        assert_eq!(req, decoded);

        let mut with_trailing = frame.clone();
        with_trailing.push(0);
        assert!(matches!(
            Request::decode_frame(&with_trailing),
            Err(ProtoError::TrailingBytes(1))
        ));

        let truncated = &frame[..frame.len() - 1];
        assert!(Request::decode_frame(truncated).is_err());
    }

    for resp in sample_responses() {
        let frame = resp.encode_frame().expect("encode response");
        let decoded = Response::decode_frame(&frame).expect("decode response");
        assert_eq!(resp, decoded);

        let mut with_trailing = frame.clone();
        with_trailing.push(0x42);
        assert!(matches!(
            Response::decode_frame(&with_trailing),
            Err(ProtoError::TrailingBytes(1))
        ));
    }
}

#[test]
fn compiled_shader_validation_rejects_every_bad_manifest_invariant() {
    let base_vs = make_valid_vs(ShaderTarget::Gfx1036, false, None);
    let base_fs = make_valid_fs(ShaderTarget::Gfx12, DEFAULT_MRT_REMAP, true);
    let base_cs = make_valid_cs(ShaderTarget::Gfx12);

    // Target mismatch
    assert!(base_vs.validate(Some(ShaderTarget::Gfx12)).is_err());

    // abi.gfx10 mismatch
    let mut bad = base_vs.clone();
    bad.manifest.abi.gfx10 = false;
    assert!(bad.validate(None).is_err());

    // Empty code / tampered digest / mismatched code_len_dwords
    let mut bad = base_vs.clone();
    bad.code.clear();
    bad.manifest.code_len_dwords = 0;
    assert!(bad.validate(None).is_err());

    let mut bad = base_vs.clone();
    bad.code[0] ^= 1;
    assert!(matches!(
        bad.validate(None),
        Err(ProtoError::ChecksumMismatch(_))
    ));

    let mut bad = base_vs.clone();
    bad.manifest.code_len_dwords += 1;
    assert!(bad.validate(None).is_err());

    // VGPR / SGPR / LDS / scratch limits
    for (vgprs, sgprs, lds, scratch) in [
        (0, 16, 0, 0),
        (257, 16, 0, 0),
        (16, 0, 0, 0),
        (16, 107, 0, 0),
        (16, 16, 65_537, 0),
        (16, 16, 0, 65_537),
    ] {
        let mut bad = base_vs.clone();
        bad.manifest.vgprs = vgprs;
        bad.manifest.sgprs = sgprs;
        bad.manifest.lds_bytes = lds;
        bad.manifest.scratch_dwords = scratch;
        assert!(bad.validate(None).is_err());
    }

    // user_sgprs > 16
    let mut bad = base_vs.clone();
    bad.manifest.abi.buffers = (0..10).map(|i| (0, i)).collect();
    assert!(bad.validate(None).is_err());

    // images without descriptor_table = true
    let mut bad = base_fs.clone();
    bad.manifest.abi.descriptor_table = false;
    assert!(bad.validate(None).is_err());

    // duplicate physical slot in mrt_remap
    let mut bad = base_fs.clone();
    bad.manifest.mrt_remap = [0, 0, 0xff, 0xff];
    assert!(bad.validate(None).is_err());

    // non-identity mrt_remap on VS
    let mut bad = base_vs.clone();
    bad.manifest.mrt_remap = [0, 0xff, 0xff, 0xff];
    assert!(bad.validate(None).is_err());

    // gs_prim_export on Gfx1036
    let mut bad = base_vs.clone();
    bad.manifest.gs_prim_export = true;
    bad.manifest.abi.gs_prim_export = true;
    assert!(bad.validate(None).is_err());

    // compute local_size product > 1024 or 0
    let mut bad = base_cs.clone();
    bad.manifest.local_size = [32, 32, 2];
    assert!(bad.validate(None).is_err());
    let mut bad = base_cs.clone();
    bad.manifest.local_size = [0, 1, 1];
    assert!(bad.validate(None).is_err());

    // round-trip preservation of abi.gfx10 and abi.descriptor_table
    for cs in [&base_vs, &base_fs, &base_cs] {
        let bytes = cs.encode_bytes().unwrap();
        let dec = CompiledShader::decode_bytes(&bytes).unwrap();
        assert_eq!(dec, *cs);
        assert_eq!(dec.manifest.abi.gfx10, cs.manifest.abi.gfx10);
        assert_eq!(
            dec.manifest.abi.descriptor_table,
            cs.manifest.abi.descriptor_table
        );
    }
}

#[test]
fn aot_archive_validation_and_lookup_invariants() {
    let arch = make_valid_aot_archive(ShaderTarget::Gfx1036);
    let bytes = arch.encode().expect("encode aot");
    let dec = AotArchive::decode(&bytes).expect("decode aot");
    assert_eq!(dec, arch);

    // Lookup by id and by (spirv_sha256, layout_hash, mrt_remap)
    let e2 = dec.get_by_id(SystemShaderId(2)).expect("id 2");
    let e27 = dec.get_by_id(SystemShaderId(27)).expect("id 27");
    assert_eq!(
        dec.find_by_source(
            &e2.source_spirv_sha256,
            &e2.vertex_layout_hash,
            DEFAULT_MRT_REMAP
        )
        .map(|e| e.id),
        Some(SystemShaderId(2))
    );
    assert_eq!(
        dec.find_by_source(
            &e27.source_spirv_sha256,
            &e27.vertex_layout_hash,
            [0xff, 0, 0xff, 0xff]
        )
        .map(|e| e.id),
        Some(SystemShaderId(27))
    );

    // Tampered archive byte fails checksum BEFORE decode
    let mut tampered = bytes.clone();
    tampered[20] ^= 0x80;
    assert!(matches!(
        AotArchive::decode(&tampered),
        Err(ProtoError::ChecksumMismatch(_))
    ));

    // 0-based id rejected
    let mut bad = arch.clone();
    bad.entries[0].id = SystemShaderId(0);
    assert!(bad.validate().is_err());

    // Duplicate id rejected
    let mut bad = arch.clone();
    bad.entries[1].id = SystemShaderId(1);
    assert!(bad.validate().is_err());

    // Path traversal name rejected
    let mut bad = arch.clone();
    bad.entries[0].name = "../etc/passwd".to_string();
    assert!(bad.validate().is_err());

    // Duplicate (source_spirv_sha256, vertex_layout_hash, mrt_remap) rejected
    let mut bad = arch.clone();
    let dup = bad.entries[1].clone();
    let mut dup2 = dup;
    dup2.id = SystemShaderId(99);
    dup2.name = "scene.frag.dup".to_string();
    bad.entries.push(dup2);
    assert!(bad.validate().is_err());
}

#[test]
fn shader_abi_checked_offsets_match_compiler_layout() {
    let abi = ShaderAbi {
        stage: ShaderStage::Fragment,
        buffers: vec![(0, 0), (0, 1), (0, 2)], // 24 bytes -> aligned to 32
        images: vec![(1, 0), (1, 1)],         // 64 bytes -> 96
        samplers: vec![(1, 0)],               // 16 bytes -> 112
        accel_structs: vec![(2, 0)],          // 16 bytes -> 128
        descriptor_arrays: vec![DescArrayDecl {
            set: 3,
            binding: 0,
            kind: DescArrayKind::SampledImage,
            max_count: Some(16),
        }], // 16 bytes -> 144
        push: true,
        inline_push_dwords: 0,
        num_workgroups: false,
        draw_index: false,
        view_index: false,
        descriptor_table: true,
        buffer_sizes: true, // + 3 * 4 = 12 -> 156
        vertex_buffer_sizes: false,
        vs_params: 0,
        gs_prim_export: false,
        gfx10: true,
        vertex_attributes: vec![],
    };
    assert_eq!(abi.try_desc_buffer_offset(0).unwrap(), 0);
    assert_eq!(abi.try_desc_buffer_offset(2).unwrap(), 16);
    assert_eq!(abi.try_desc_images_base().unwrap(), 32);
    assert_eq!(abi.try_desc_image_offset(1).unwrap(), 64);
    assert_eq!(abi.try_desc_samplers_base().unwrap(), 96);
    assert_eq!(abi.try_desc_accels_base().unwrap(), 112);
    assert_eq!(abi.try_desc_arrays_base().unwrap(), 128);
    assert_eq!(abi.try_desc_buffer_sizes_base().unwrap(), 144);
    assert_eq!(abi.try_desc_buffer_size_offset(2).unwrap(), 152);
    assert_eq!(abi.try_desc_table_bytes().unwrap(), 156);
    assert_eq!(abi.desc_table_sgpr(), Some(0));
    assert_eq!(abi.push_sgpr(), Some(2));
    assert_eq!(abi.user_sgprs_usize(), 4);
    assert_eq!(abi.input_sgprs(), 5);
}

#[test]
fn state_machine_rejects_all_protocol_violations_and_poisons_session() {
    let arch = make_valid_aot_archive(ShaderTarget::Gfx1036);
    let catalog: HashMap<SystemShaderId, AotCatalogEntry> =
        arch.catalog().into_iter().map(|e| (e.id, e)).collect();
    let cfg = ValidatorConfig {
        expected_target: Some(ShaderTarget::Gfx1036),
        supports_show: true,
        supports_export_share: true,
        aot_catalog: catalog,
    };

    // 1. Pre-handshake op rejected & poisons session
    let mut v = SessionValidator::new(cfg.clone());
    assert!(v.validate(&Request::GetTiming).is_err());
    assert!(v.is_poisoned());
    assert!(matches!(
        v.validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 64,
            flags: 0,
        }),
        Err(ProtoError::SessionPoisoned)
    ));

    // Helper: handshaken validator
    let handshaken = || {
        let mut v = SessionValidator::new(cfg.clone());
        v.validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 64,
            flags: 0,
        })
        .unwrap();
        v
    };

    // 2. Duplicate handshake rejected
    let mut v = handshaken();
    assert!(v
        .validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 64,
            flags: 0,
        })
        .is_err());
    assert!(v.is_poisoned());

    // 3. ID reuse after destroy & non-monotonic ID rejected
    let mut v = handshaken();
    v.validate(&Request::CreateBuffer {
        id: 2,
        usage: BufferUse::Vertex,
        total_bytes: 32,
        data: vec![0; 32],
    })
    .unwrap();
    v.validate(&Request::DestroyBuffer { id: 2 }).unwrap();
    assert!(v
        .validate(&Request::CreateBuffer {
            id: 2,
            usage: BufferUse::Vertex,
            total_bytes: 32,
            data: vec![0; 32],
        })
        .is_err());

    let mut v = handshaken();
    v.validate(&Request::CreateBuffer {
        id: 5,
        usage: BufferUse::Vertex,
        total_bytes: 32,
        data: vec![0; 32],
    })
    .unwrap();
    assert!(v
        .validate(&Request::CreateBuffer {
            id: 4,
            usage: BufferUse::Vertex,
            total_bytes: 32,
            data: vec![0; 32],
        })
        .is_err());

    // 4. WriteBuffer on ready Vertex/Index rejected
    let mut v = handshaken();
    v.validate(&Request::CreateBuffer {
        id: 1,
        usage: BufferUse::Vertex,
        total_bytes: 32,
        data: vec![0; 32],
    })
    .unwrap();
    assert!(v
        .validate(&Request::WriteBuffer {
            id: 1,
            offset: 0,
            data: vec![1; 4],
        })
        .is_err());

    // 5. WriteBuffer past logical Joints size (even when <= JOINTS_BLOCK) rejected
    let mut v = handshaken();
    v.validate(&Request::CreateBuffer {
        id: 1,
        usage: BufferUse::Joints,
        total_bytes: 96, // 2 joints, well below JOINTS_BLOCK (12288)
        data: vec![0; 96],
    })
    .unwrap();
    const {
        assert!(96 < JOINTS_BLOCK);
    }
    assert!(v
        .validate(&Request::WriteBuffer {
            id: 1,
            offset: 48,
            data: vec![0; 96], // 144 > 96 logical bytes
        })
        .is_err());

    // 6. CreateTextureGroup plain/sRGB mismatch & cascade destroy
    let mut v = handshaken();
    v.validate(&Request::CreateTexture {
        id: 1,
        plain: false, // sRGB
        levels: vec![(2, 2)],
        data: vec![0; 16],
    })
    .unwrap();
    v.validate(&Request::CreateTexture {
        id: 2,
        plain: true, // plain
        levels: vec![(2, 2)],
        data: vec![0; 16],
    })
    .unwrap();
    // Valid group: slot 0 = sRGB(1), slot 1 = plain(2)
    v.validate(&Request::CreateTextureGroup {
        id: 3,
        members: [Some(1), Some(2), None, None, None],
    })
    .unwrap();
    // Destroying member 2 cascade-destroys group 3
    v.validate(&Request::DestroyTexture { id: 2 }).unwrap();
    assert!(v.validate(&Request::DestroyTexture { id: 3 }).is_err());

    // Mismatched slot 1 = sRGB fails
    let mut v = handshaken();
    v.validate(&Request::CreateTexture {
        id: 1,
        plain: false,
        levels: vec![(2, 2)],
        data: vec![0; 16],
    })
    .unwrap();
    assert!(v
        .validate(&Request::CreateTextureGroup {
            id: 2,
            members: [None, Some(1), None, None, None],
        })
        .is_err());

    // 7. depth_only && depth_equal rejected
    let mut v = handshaken();
    assert!(v
        .validate(&Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: true,
                depth_equal: true,
            }),
        })
        .is_err());

    // 8. Full valid shadow -> scene with depth_prepass, plus violations:
    //    - sampling undrawn shadow target
    //    - depth_only inside pass.draws
    //    - non-depth_only inside pass.depth_prepass
    //    - draw.constants mismatch
    //    - incomplete chunked buffer bound in draw
    //    - Rows first + count overflow
    //    - ReadColour in ReadbackMode::Shown
    let setup_scene = || {
        let mut v = handshaken();
        // Vertex (1), Index (2), Rows (3), Shadow target (1)
        v.validate(&Request::CreateBuffer {
            id: 1,
            usage: BufferUse::Vertex,
            total_bytes: 96,
            data: vec![0; 96],
        })
        .unwrap();
        v.validate(&Request::CreateBuffer {
            id: 2,
            usage: BufferUse::Index,
            total_bytes: 12,
            data: vec![0; 12],
        })
        .unwrap();
        v.validate(&Request::CreateBuffer {
            id: 3,
            usage: BufferUse::Rows,
            total_bytes: u64::from(ROW_BYTES) * 2,
            data: vec![0; (ROW_BYTES as usize) * 2],
        })
        .unwrap();
        // Incomplete chunked buffer (4)
        v.validate(&Request::CreateBuffer {
            id: 4,
            usage: BufferUse::Vertex,
            total_bytes: 64,
            data: vec![0; 32],
        })
        .unwrap();
        v.validate(&Request::CreateShadowTarget { id: 1, side: 256 })
            .unwrap();
        // Pipeline 1: shadow (vertex only, depth_only=false)
        v.validate(&Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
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
        })
        .unwrap();
        // Pipeline 2: depth_only prepass
        v.validate(&Request::LoadCompiledPipeline {
            id: 2,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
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
        })
        .unwrap();
        // Pipeline 3: scene colour (depth_equal=true)
        v.validate(&Request::LoadCompiledPipeline {
            id: 3,
            desc: Box::new(PipelineCreateDesc {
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
                depth_equal: true,
            }),
        })
        .unwrap();
        // Pipeline 4: rows scene pipeline
        let vs_rows = make_valid_vs(ShaderTarget::Gfx1036, true, None);
        v.validate(&Request::LoadCompiledPipeline {
            id: 4,
            desc: Box::new(PipelineCreateDesc {
                vertex: ShaderRef::Compiled(Box::new(vs_rows)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 128,
                rows: true,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: false,
                depth_only: false,
                depth_equal: false,
            }),
        })
        .unwrap();
        v
    };

    let base_draw = |constants_len: usize, pipe: Option<u32>| DrawDesc {
        vertices: 1,
        indices: 2,
        index_count: 3,
        constants: vec![0u8; constants_len],
        texture: None,
        pipeline: pipe,
        rows: None,
        joints: None,
        own: None,
    };

    // Sampling undrawn shadow target rejected
    let mut v = setup_scene();
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![base_draw(128, None)],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    let run_shadow = |v: &mut SessionValidator| {
        v.validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 1,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![base_draw(64, None)],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .unwrap();
    };

    // depth_only inside pass.draws rejected
    let mut v = setup_scene();
    run_shadow(&mut v);
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![base_draw(64, Some(2))],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // non-depth_only inside pass.depth_prepass rejected
    let mut v = setup_scene();
    run_shadow(&mut v);
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![base_draw(128, Some(3))],
                draws: vec![base_draw(128, None)],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // draw.constants length mismatch rejected
    let mut v = setup_scene();
    run_shadow(&mut v);
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![base_draw(64, None)],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // Incomplete chunked buffer bound in draw rejected
    let mut v = setup_scene();
    run_shadow(&mut v);
    let mut incomplete_draw = base_draw(128, None);
    incomplete_draw.vertices = 4;
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![incomplete_draw],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // Rows first + count overflow rejected
    let mut v = setup_scene();
    run_shadow(&mut v);
    let mut rows_draw = base_draw(128, Some(4));
    rows_draw.rows = Some(RowsDesc {
        buffer: 3,
        first: u32::MAX,
        count: 1,
    });
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![rows_draw],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // Valid scene pass with depth_prepass + ReadColour rejected in ReadbackMode::Shown
    let mut v = setup_scene();
    run_shadow(&mut v);
    v.validate(&Request::SetReadback {
        mode: ReadbackMode::Shown,
    })
    .unwrap();
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 3,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![0; 16],
            depth_prepass: vec![base_draw(64, Some(2))],
            draws: vec![base_draw(128, None)],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .unwrap();
    // ReadShown succeeds in Shown mode
    v.validate(&Request::ReadShown {
        start_row: 0,
        row_count: 64,
    })
    .unwrap();
    // ReadColour rejected in Shown mode and permanently poisons session
    assert!(v
        .validate(&Request::ReadColour {
            start_row: 0,
            row_count: 64,
        })
        .is_err());
    assert!(v.is_poisoned());
    assert!(matches!(
        v.validate(&Request::GetTiming),
        Err(ProtoError::SessionPoisoned)
    ));
}

#[test]
fn shm_copy_first_bounds_and_concurrent_mutation() {
    let data = vec![0x5au8; 128];
    // Exact boundary succeeds
    assert_eq!(copy_from_shm(&data, 0, 128, 128).unwrap(), data);
    assert_eq!(copy_from_shm(&data, 128, 0, 128).unwrap(), Vec::<u8>::new());
    // Cap exceeded rejected before alloc
    assert!(matches!(
        copy_from_shm(&data, 0, 65, 64),
        Err(ProtoError::CapExceeded { .. })
    ));
    // Overflow rejected
    assert!(matches!(
        copy_from_shm(&data, usize::MAX, 1, 64),
        Err(ProtoError::ArithmeticOverflow(_))
    ));
    // Out of bounds rejected
    assert!(matches!(
        copy_from_shm(&data, 100, 29, 64),
        Err(ProtoError::ShmOutOfBounds { .. })
    ));

    // Multi-threaded hostile SHM writer mutating a shared frame buffer concurrently
    // while readers copy-first via `copy_from_shm_ptr` and decode.
    let valid_frame = Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 640,
        height: 480,
        flags: 0,
    }
    .encode_frame()
    .unwrap();
    let frame_len = valid_frame.len();
    let shm: Arc<Vec<AtomicU8>> = Arc::new(
        valid_frame
            .iter()
            .map(|&b| AtomicU8::new(b))
            .collect(),
    );
    let stop = Arc::new(AtomicBool::new(false));

    let writer_shm = Arc::clone(&shm);
    let writer_stop = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut rng = SplitMix64::new(0xdead_beef_cafe_1234);
        while !writer_stop.load(Ordering::Relaxed) {
            let idx = rng.next_usize(writer_shm.len());
            writer_shm[idx].store(rng.next_u8(), Ordering::Relaxed);
        }
    });

    let mut decoded_ok = 0usize;
    let mut decoded_err = 0usize;
    for _ in 0..5_000 {
        // SAFETY: `shm` is backed by `AtomicU8` (same size/alignment as `u8`) and lives
        // for the entire loop; `copy_from_shm_ptr` performs volatile single-byte loads
        // into a private Vec<u8> before any parsing occurs.
        let copy = unsafe {
            copy_from_shm_ptr(
                shm.as_ptr().cast::<u8>(),
                shm.len(),
                0,
                frame_len,
                MAX_FRAME_BYTES,
            )
        }
        .expect("bounded copy succeeds");
        match Request::decode_frame(&copy) {
            Ok(_) => decoded_ok += 1,
            Err(_) => decoded_err += 1,
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().expect("writer thread");
    assert_eq!(decoded_ok + decoded_err, 5_000);
}

#[test]
fn fuzz_wire_and_formats_100k_mutations_zero_panics() {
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
        .unwrap_or(0xA7E1_0000_57A6_E103);
    let total_iters = std::env::var("ATRIUM_FUZZ_ITERS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100_000);
    assert!(
        total_iters >= 100_000,
        "fuzz suite must execute >= 100,000 mutations"
    );

    let mut rng = SplitMix64::new(seed);

    // Build structured + adversarial wire frame corpus.
    let mut wire_corpus: Vec<Vec<u8>> = Vec::new();
    for req in sample_requests() {
        wire_corpus.push(req.encode_frame().unwrap());
    }
    for resp in sample_responses() {
        wire_corpus.push(resp.encode_frame().unwrap());
    }
    // Adversarial wire headers
    wire_corpus.push(b"NOPE\x01\x00\x01\x00\x00\x00\x00\x00".to_vec());
    wire_corpus.push(b"AGNP\x02\x00\x01\x00\x00\x00\x00\x00".to_vec());
    wire_corpus.push(b"AGNP\x01\x00\xff\x7f\x00\x00\x00\x00".to_vec());
    let mut huge_len = Vec::new();
    huge_len.extend_from_slice(&PROTOCOL_MAGIC);
    huge_len.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    huge_len.extend_from_slice(&0x0001u16.to_le_bytes());
    huge_len.extend_from_slice(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes());
    wire_corpus.push(huge_len);
    let mut u32max_len = Vec::new();
    u32max_len.extend_from_slice(&PROTOCOL_MAGIC);
    u32max_len.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    u32max_len.extend_from_slice(&0x0002u16.to_le_bytes());
    u32max_len.extend_from_slice(&u32::MAX.to_le_bytes());
    wire_corpus.push(u32max_len);

    // Build CompiledShader corpus.
    let shader_corpus: Vec<Vec<u8>> = vec![
        make_valid_vs(ShaderTarget::Gfx1036, false, None)
            .encode_bytes()
            .unwrap(),
        make_valid_vs(ShaderTarget::Gfx12, true, None)
            .encode_bytes()
            .unwrap(),
        make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, true)
            .encode_bytes()
            .unwrap(),
        make_valid_fs(ShaderTarget::Gfx12, [0xff, 0, 0xff, 0xff], false)
            .encode_bytes()
            .unwrap(),
        make_valid_cs(ShaderTarget::Gfx12).encode_bytes().unwrap(),
    ];

    // Build AotArchive corpus.
    let aot_corpus: Vec<Vec<u8>> = vec![
        make_valid_aot_archive(ShaderTarget::Gfx1036)
            .encode()
            .unwrap(),
        make_valid_aot_archive(ShaderTarget::Gfx12)
            .encode()
            .unwrap(),
    ];

    // Build CompileRequest / CompileResponse corpus.
    let creq = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Vertex,
        vertex_attrs: vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None).unwrap(),
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vec![0x0723_0203, 0x0001_0000, 0, 1, 0],
    };
    let cresp_ok =
        CompileResponse::Ok(Box::new(make_valid_vs(ShaderTarget::Gfx1036, false, None)));
    let cresp_err = CompileResponse::Err("bad spir-v".to_string());
    let compile_corpus: Vec<Vec<u8>> = vec![
        encode_compile_request(&creq).unwrap(),
        encode_compile_response(&cresp_ok).unwrap(),
        encode_compile_response(&cresp_err).unwrap(),
    ];

    let validator_cfg = ValidatorConfig {
        expected_target: Some(ShaderTarget::Gfx1036),
        supports_show: true,
        supports_export_share: true,
        aot_catalog: make_valid_aot_archive(ShaderTarget::Gfx1036)
            .catalog()
            .into_iter()
            .map(|e| (e.id, e))
            .collect(),
    };

    let mut deep_wire_decodes = 0usize;
    let mut deep_aot_decodes = 0usize;
    let mut total_errors = 0usize;

    for iter in 0..total_iters {
        match iter % 10 {
            // 50%: AGNP wire frames (with ~50% header-length re-sync into deep decoders + validator)
            0..=4 => {
                let mut buf = wire_corpus[rng.next_usize(wire_corpus.len())].clone();
                mutate_bytes(&mut rng, &mut buf, &wire_corpus);
                if buf.len() >= FRAME_HEADER_BYTES && (rng.next_u8() & 1) == 0 {
                    buf[0..4].copy_from_slice(&PROTOCOL_MAGIC);
                    buf[4..6].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
                    let payload_len = (buf.len() - FRAME_HEADER_BYTES) as u32;
                    buf[8..12].copy_from_slice(&payload_len.to_le_bytes());
                }
                let _ = decode_header(&buf);
                match Request::decode_frame(&buf) {
                    Ok(req) => {
                        deep_wire_decodes += 1;
                        let mut v = SessionValidator::new(validator_cfg.clone());
                        let _ = v.validate(&Request::Handshake {
                            client_version: PROTOCOL_VERSION,
                            width: 128,
                            height: 128,
                            flags: 0,
                        });
                        let _ = v.validate(&req);
                    }
                    Err(_) => {
                        total_errors += 1;
                    }
                }
                match Response::decode_frame(&buf) {
                    Ok(_) => deep_wire_decodes += 1,
                    Err(_) => total_errors += 1,
                }
            }
            // 20%: CompiledShader binary decoder + validate + round-trip property
            5..=6 => {
                let mut buf = shader_corpus[rng.next_usize(shader_corpus.len())].clone();
                mutate_bytes(&mut rng, &mut buf, &shader_corpus);
                match CompiledShader::decode_bytes(&buf) {
                    Ok(cs) => {
                        if cs.validate(None).is_ok() {
                            let re = cs.encode_bytes().expect("valid shader re-encodes");
                            let dec2 =
                                CompiledShader::decode_bytes(&re).expect("valid shader re-decodes");
                            assert_eq!(cs, dec2);
                        } else {
                            total_errors += 1;
                        }
                    }
                    Err(_) => total_errors += 1,
                }
            }
            // 15%: AotArchive decoder (25% re-hashed body so mutations hit deep AotEntry/Shader decoders)
            7..=8 if iter % 20 != 18 => {
                let mut buf = aot_corpus[rng.next_usize(aot_corpus.len())].clone();
                mutate_bytes(&mut rng, &mut buf, &aot_corpus);
                if buf.len() >= 44 && (rng.next_u8() & 3) == 0 {
                    buf[0..4].copy_from_slice(&AOT_MAGIC);
                    buf[4..6].copy_from_slice(&AOT_VERSION.to_le_bytes());
                    let body_len = buf.len() - 32;
                    let digest: [u8; 32] = Sha256::digest(&buf[..body_len]).into();
                    buf[body_len..].copy_from_slice(&digest);
                }
                match AotArchive::decode(&buf) {
                    Ok(arch) => {
                        deep_aot_decodes += 1;
                        let re = arch.encode().expect("valid archive re-encodes");
                        let dec2 = AotArchive::decode(&re).expect("valid archive re-decodes");
                        assert_eq!(arch, dec2);
                    }
                    Err(_) => total_errors += 1,
                }
            }
            // 15%: CompileRequest / CompileResponse ASCC IPC frames (50% header re-sync)
            _ => {
                let mut buf = compile_corpus[rng.next_usize(compile_corpus.len())].clone();
                mutate_bytes(&mut rng, &mut buf, &compile_corpus);
                if buf.len() >= 12 && (rng.next_u8() & 1) == 0 {
                    buf[0..4].copy_from_slice(&COMPILE_IPC_MAGIC);
                    buf[4..6].copy_from_slice(&COMPILE_IPC_VERSION.to_le_bytes());
                    buf[6..8].copy_from_slice(&0u16.to_le_bytes());
                    let payload_len = (buf.len() - 12) as u32;
                    buf[8..12].copy_from_slice(&payload_len.to_le_bytes());
                }
                if decode_compile_request(&buf).is_err() {
                    total_errors += 1;
                }
                if decode_compile_response(&buf).is_err() {
                    total_errors += 1;
                }
            }
        }
    }

    assert!(
        total_errors > 50_000,
        "fuzzer must exercise real rejections (got {total_errors})"
    );
    assert!(
        deep_wire_decodes > 0,
        "header re-sync must penetrate into deep wire decoders"
    );
    let _ = deep_aot_decodes;
}

fn validator_with_basic_resources() -> SessionValidator {
    let arch = make_valid_aot_archive(ShaderTarget::Gfx1036);
    let catalog: HashMap<SystemShaderId, AotCatalogEntry> =
        arch.catalog().into_iter().map(|e| (e.id, e)).collect();
    let cfg = ValidatorConfig {
        expected_target: Some(ShaderTarget::Gfx1036),
        supports_show: true,
        supports_export_share: true,
        aot_catalog: catalog,
    };
    let mut v = SessionValidator::new(cfg);
    v.validate(&Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 64,
        height: 64,
        flags: 0,
    })
    .unwrap();
    // Vertex buffer (1), Index buffer (2), Own 64B buffer (3), Shadow target (1)
    v.validate(&Request::CreateBuffer {
        id: 1,
        usage: BufferUse::Vertex,
        total_bytes: 96,
        data: vec![0; 96],
    })
    .unwrap();
    v.validate(&Request::CreateBuffer {
        id: 2,
        usage: BufferUse::Index,
        total_bytes: 12,
        data: vec![0; 12],
    })
    .unwrap();
    v.validate(&Request::CreateBuffer {
        id: 3,
        usage: BufferUse::Own,
        total_bytes: u64::from(OWN_BYTES),
        data: vec![0; OWN_BYTES as usize],
    })
    .unwrap();
    v.validate(&Request::CreateShadowTarget { id: 1, side: 256 })
        .unwrap();
    // Shadow pipeline (1) + mark shadow target 1 drawn
    v.validate(&Request::LoadCompiledPipeline {
        id: 1,
        desc: Box::new(PipelineCreateDesc {
            vertex: ShaderRef::SystemAot(SystemShaderId(1)),
            fragment: None,
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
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
    })
    .unwrap();
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 1,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![],
            depth_prepass: vec![],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 3,
                constants: vec![0; 64],
                texture: None,
                pipeline: None,
                rows: None,
                joints: None,
                own: None,
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .unwrap();
    v
}

#[test]
fn regression_bug1_finish_and_own_pipeline_draw_requirements() {
    // Positive control: finish=true, own=false pipeline accepts draw.own = Some(3).
    let mut v = validator_with_basic_resources();
    v.validate(&Request::LoadCompiledPipeline {
        id: 2,
        desc: Box::new(PipelineCreateDesc {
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
            finish: true,
            cut: false,
            depth_only: false,
            depth_equal: false,
        }),
    })
    .expect("finish=true, own=false pipeline must be accepted");
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.1, 0.2, 0.3, 1.0],
            frame_constants: vec![0; 16],
            depth_prepass: vec![],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 3,
                constants: vec![0; 128],
                texture: None,
                pipeline: None,
                rows: None,
                joints: None,
                own: Some(3),
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .expect("finish pipeline draw with own=Some(3) must succeed");

    // Negative control: finish=true, own=false pipeline rejects draw.own = None and poisons session.
    let err = v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![],
            depth_prepass: vec![],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 3,
                constants: vec![0; 128],
                texture: None,
                pipeline: None,
                rows: None,
                joints: None,
                own: None,
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    });
    assert!(err.is_err(), "finish pipeline draw missing own must fail");
    assert!(v.is_poisoned());

    // Positive & negative controls for own=true, finish=false pipeline.
    let mut v = validator_with_basic_resources();
    v.validate(&Request::LoadCompiledPipeline {
        id: 2,
        desc: Box::new(PipelineCreateDesc {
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
            own: true,
            finish: false,
            cut: false,
            depth_only: false,
            depth_equal: false,
        }),
    })
    .unwrap();
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 2,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![],
            depth_prepass: vec![],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 3,
                constants: vec![0; 128],
                texture: None,
                pipeline: None,
                rows: None,
                joints: None,
                own: Some(3),
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .expect("own=true pipeline accepts draw.own=Some(3)");
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 2,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![DrawDesc {
                    vertices: 1,
                    indices: 2,
                    index_count: 3,
                    constants: vec![0; 128],
                    texture: None,
                    pipeline: None,
                    rows: None,
                    joints: None,
                    own: None,
                }],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // Negative control: plain pipeline (own=false, finish=false) rejects draw.own = Some(3).
    let mut v = validator_with_basic_resources();
    v.validate(&Request::LoadCompiledPipeline {
        id: 2,
        desc: Box::new(PipelineCreateDesc {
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
        }),
    })
    .unwrap();
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 2,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![DrawDesc {
                    vertices: 1,
                    indices: 2,
                    index_count: 3,
                    constants: vec![0; 128],
                    texture: None,
                    pipeline: None,
                    rows: None,
                    joints: None,
                    own: Some(3),
                }],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());
}

#[test]
fn regression_bug2_depth_only_cut_finish_fragment_matrix() {
    // Positive control 1: Ludus depth_cut_pipelines (depth_only=true, cut=true, finish=true, fragment=Some)
    // accepted AND requires draw.own = Some(3) in pass.depth_prepass.
    let mut v = validator_with_basic_resources();
    v.validate(&Request::LoadCompiledPipeline {
        id: 2,
        desc: Box::new(PipelineCreateDesc {
            vertex: ShaderRef::SystemAot(SystemShaderId(1)),
            fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
            draw_constants: 64,
            rows: false,
            skin_offset: None,
            blend: None,
            show: false,
            own: false,
            finish: true,
            cut: true,
            depth_only: true,
            depth_equal: false,
        }),
    })
    .expect("depth_only + cut + finish + fragment must succeed");
    // Scene colour pipeline (id 3)
    v.validate(&Request::LoadCompiledPipeline {
        id: 3,
        desc: Box::new(PipelineCreateDesc {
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
            depth_equal: true,
        }),
    })
    .unwrap();
    // Positive control 2: depth_only=true, cut=true, finish=false, fragment=Some (no own required).
    v.validate(&Request::LoadCompiledPipeline {
        id: 4,
        desc: Box::new(PipelineCreateDesc {
            vertex: ShaderRef::SystemAot(SystemShaderId(1)),
            fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
            draw_constants: 64,
            rows: false,
            skin_offset: None,
            blend: None,
            show: false,
            own: false,
            finish: false,
            cut: true,
            depth_only: true,
            depth_equal: false,
        }),
    })
    .expect("depth_only + cut + !finish + fragment must succeed");

    // Prepass draw with pipeline 2 (finish=true) + own=Some(3) and pipeline 4 (finish=false) + own=None succeeds.
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 3,
            shadow: 1,
            clear: [0.0; 4],
            frame_constants: vec![],
            depth_prepass: vec![
                DrawDesc {
                    vertices: 1,
                    indices: 2,
                    index_count: 3,
                    constants: vec![0; 64],
                    texture: None,
                    pipeline: Some(2),
                    rows: None,
                    joints: None,
                    own: Some(3),
                },
                DrawDesc {
                    vertices: 1,
                    indices: 2,
                    index_count: 3,
                    constants: vec![0; 64],
                    texture: None,
                    pipeline: Some(4),
                    rows: None,
                    joints: None,
                    own: None,
                },
            ],
            draws: vec![DrawDesc {
                vertices: 1,
                indices: 2,
                index_count: 3,
                constants: vec![0; 128],
                texture: None,
                pipeline: None,
                rows: None,
                joints: None,
                own: None,
            }],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .expect("depth_cut prepass draws with matching own presence must succeed");

    // Negative control: depth_only + cut + finish pipeline rejects draw.own = None in prepass.
    assert!(v
        .validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 3,
                shadow: 1,
                clear: [0.0; 4],
                frame_constants: vec![],
                depth_prepass: vec![DrawDesc {
                    vertices: 1,
                    indices: 2,
                    index_count: 3,
                    constants: vec![0; 64],
                    texture: None,
                    pipeline: Some(2),
                    rows: None,
                    joints: None,
                    own: None,
                }],
                draws: vec![],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        })
        .is_err());

    // Negative controls: invalid depth_only combinations must all be rejected.
    let bad_cases: [(&str, PipelineCreateDesc); 7] = [
        (
            "depth_only + fragment + !cut",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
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
            },
        ),
        (
            "depth_only + finish + !cut (with fragment)",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: true,
                cut: false,
                depth_only: true,
                depth_equal: false,
            },
        ),
        (
            "depth_only + finish + !cut (no fragment)",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: true,
                cut: false,
                depth_only: true,
                depth_equal: false,
            },
        ),
        (
            "depth_only + cut + no fragment",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: None,
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: false,
                finish: false,
                cut: true,
                depth_only: true,
                depth_equal: false,
            },
        ),
        (
            "depth_only + show",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: true,
                own: false,
                finish: false,
                cut: true,
                depth_only: true,
                depth_equal: false,
            },
        ),
        (
            "depth_only + blend",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: Some(BlendMode::Over),
                show: false,
                own: false,
                finish: false,
                cut: true,
                depth_only: true,
                depth_equal: false,
            },
        ),
        (
            "depth_only + own",
            PipelineCreateDesc {
                vertex: ShaderRef::SystemAot(SystemShaderId(1)),
                fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
                vertex_stride: 32,
                uv_offset: Some(12),
                normal_offset: Some(20),
                draw_constants: 64,
                rows: false,
                skin_offset: None,
                blend: None,
                show: false,
                own: true,
                finish: false,
                cut: true,
                depth_only: true,
                depth_equal: false,
            },
        ),
    ];

    for (label, desc) in bad_cases {
        let mut v = validator_with_basic_resources();
        let res = v.validate(&Request::LoadCompiledPipeline {
            id: 2,
            desc: Box::new(desc),
        });
        assert!(res.is_err(), "expected rejection for {label}");
        assert!(v.is_poisoned(), "session must poison on {label}");
    }
}

#[test]
fn regression_bug3_hostile_manifest_wire_and_clear_hardening() {
    // --- BUG-3a: sgprs >= abi.input_sgprs() ---
    for base in [
        make_valid_vs(ShaderTarget::Gfx1036, false, None),
        make_valid_vs(ShaderTarget::Gfx12, true, None),
        make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, false),
        make_valid_cs(ShaderTarget::Gfx12),
    ] {
        let min_sgprs = u32::from(base.manifest.abi.input_sgprs());
        assert!(min_sgprs >= 2);
        // Exact boundary succeeds (positive control)
        let mut exact = base.clone();
        exact.manifest.sgprs = min_sgprs;
        assert!(exact.validate(None).is_ok());
        // One below boundary fails (negative control)
        let mut under = base.clone();
        under.manifest.sgprs = min_sgprs - 1;
        assert!(under.validate(None).is_err());
        let mut one = base.clone();
        one.manifest.sgprs = 1;
        assert!(one.validate(None).is_err());
    }

    // --- BUG-3b: duplicate ps_inputs locations rejected ---
    let mut dup_ps = make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, false);
    dup_ps.manifest.ps_inputs = vec![(0, VaryingInterp::Smooth), (0, VaryingInterp::Flat)];
    assert!(dup_ps.validate(None).is_err());
    let mut uniq_ps = make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, false);
    uniq_ps.manifest.ps_inputs = vec![(0, VaryingInterp::Smooth), (2, VaryingInterp::Flat)];
    assert!(uniq_ps.validate(None).is_ok());

    // --- BUG-3c: vertex attribute duplicate location & stride/offset bounds ---
    let attr_dup = vec![
        VertexAttrDesc {
            location: 0,
            binding: 0,
            format: vertex_format::FORMAT_R32G32B32_SFLOAT,
            offset: 0,
            stride: 32,
            per_instance: false,
            divisor: 1,
        },
        VertexAttrDesc {
            location: 0,
            binding: 0,
            format: vertex_format::FORMAT_R32G32_SFLOAT,
            offset: 12,
            stride: 32,
            per_instance: false,
            divisor: 1,
        },
    ];
    let attr_zero_stride_nonzero_off = vec![VertexAttrDesc {
        location: 0,
        binding: 0,
        format: vertex_format::FORMAT_R32G32B32A32_SFLOAT,
        offset: 2048,
        stride: 0,
        per_instance: false,
        divisor: 0,
    }];
    let attr_offset_eq_stride = vec![VertexAttrDesc {
        location: 0,
        binding: 0,
        format: vertex_format::FORMAT_R32G32B32_SFLOAT,
        offset: 32,
        stride: 32,
        per_instance: false,
        divisor: 1,
    }];
    let attr_offset_gt_stride = vec![VertexAttrDesc {
        location: 0,
        binding: 0,
        format: vertex_format::FORMAT_R32G32B32_SFLOAT,
        offset: 40,
        stride: 32,
        per_instance: false,
        divisor: 1,
    }];
    for bad_attrs in [
        attr_dup,
        attr_zero_stride_nonzero_off,
        attr_offset_eq_stride,
        attr_offset_gt_stride,
    ] {
        let mut bad_vs = make_valid_vs(ShaderTarget::Gfx1036, false, None);
        bad_vs.manifest.abi.vertex_attributes = bad_attrs.clone();
        assert!(bad_vs.validate(None).is_err());

        let bad_req = CompileRequest {
            target: ShaderTarget::Gfx1036,
            stage: ShaderStage::Vertex,
            vertex_attrs: bad_attrs,
            ps_primitive_id: false,
            ps_wave64: false,
            mrt_remap: DEFAULT_MRT_REMAP,
            spirv_words: vec![0x0723_0203, 0x0001_0000, 0, 1, 0],
        };
        assert!(bad_req.validate().is_err());
        assert!(encode_compile_request(&bad_req).is_err());
    }
    // Positive controls: stride==0 && offset==0, and offset < stride
    for ok_attrs in [
        vec![VertexAttrDesc {
            location: 0,
            binding: 0,
            format: vertex_format::FORMAT_R32G32B32_SFLOAT,
            offset: 0,
            stride: 0,
            per_instance: false,
            divisor: 1,
        }],
        vec![VertexAttrDesc {
            location: 0,
            binding: 0,
            format: vertex_format::FORMAT_R32G32B32_SFLOAT,
            offset: 31,
            stride: 32,
            per_instance: false,
            divisor: 1,
        }],
    ] {
        let mut ok_vs = make_valid_vs(ShaderTarget::Gfx1036, false, None);
        ok_vs.manifest.abi.vertex_attributes = ok_attrs.clone();
        assert!(ok_vs.validate(None).is_ok());
        let ok_req = CompileRequest {
            target: ShaderTarget::Gfx1036,
            stage: ShaderStage::Vertex,
            vertex_attrs: ok_attrs,
            ps_primitive_id: false,
            ps_wave64: false,
            mrt_remap: DEFAULT_MRT_REMAP,
            spirv_words: vec![0x0723_0203, 0x0001_0000, 0, 1, 0],
        };
        assert!(ok_req.validate().is_ok());
    }

    // --- BUG-3d: cross-stage & cross-target manifest hardening ---
    let mut vs_bad_mask = make_valid_vs(ShaderTarget::Gfx1036, false, None);
    vs_bad_mask.manifest.ps_f32_output_mask = 0xff;
    assert!(vs_bad_mask.validate(None).is_err());

    let mut vs_bad_comps = make_valid_vs(ShaderTarget::Gfx1036, false, None);
    vs_bad_comps.manifest.ps_col_export_comps = [4, 0, 0, 0];
    assert!(vs_bad_comps.validate(None).is_err());

    let mut cs_bad_mask = make_valid_cs(ShaderTarget::Gfx12);
    cs_bad_mask.manifest.ps_f32_output_mask = 0x01;
    assert!(cs_bad_mask.validate(None).is_err());

    let mut cs_bad_comps = make_valid_cs(ShaderTarget::Gfx12);
    cs_bad_comps.manifest.ps_col_export_comps = [1, 0, 0, 0];
    assert!(cs_bad_comps.validate(None).is_err());

    let mut cs_bad_exports = make_valid_cs(ShaderTarget::Gfx12);
    cs_bad_exports.manifest.exports = vec![(0, 0x0f)];
    assert!(cs_bad_exports.validate(None).is_err());

    // Target 9 (TGT_NULL): allowed on Gfx1036, rejected on Gfx12.
    let mut fs_gfx10_null = make_valid_fs(ShaderTarget::Gfx1036, [0xff; 4], false);
    fs_gfx10_null.manifest.exports = vec![(9, 0x00)];
    assert!(fs_gfx10_null.validate(Some(ShaderTarget::Gfx1036)).is_ok());

    let mut fs_gfx12_null = make_valid_fs(ShaderTarget::Gfx12, [0xff; 4], false);
    fs_gfx12_null.manifest.exports = vec![(9, 0x00)];
    assert!(fs_gfx12_null.validate(Some(ShaderTarget::Gfx12)).is_err());

    // --- BUG-3e: SystemShaderId(0) rejected in ShaderRef encode AND decode ---
    let bad_pipe_req = Request::LoadCompiledPipeline {
        id: 1,
        desc: Box::new(PipelineCreateDesc {
            vertex: ShaderRef::SystemAot(SystemShaderId(0)),
            fragment: None,
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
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
    };
    assert!(
        bad_pipe_req.encode_frame().is_err(),
        "ShaderRef::encode must reject SystemShaderId(0)"
    );

    // Craft wire frame with valid SystemShaderId(1), then patch the u16 ID bytes to 0.
    let good_pipe_req = Request::LoadCompiledPipeline {
        id: 1,
        desc: Box::new(PipelineCreateDesc {
            vertex: ShaderRef::SystemAot(SystemShaderId(1)),
            fragment: Some(ShaderRef::SystemAot(SystemShaderId(2))),
            vertex_stride: 32,
            uv_offset: Some(12),
            normal_offset: Some(20),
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
    };
    let good_frame = good_pipe_req.encode_frame().unwrap();
    assert_eq!(Request::decode_frame(&good_frame).unwrap(), good_pipe_req);
    // Layout after 12B header: id:u32 (12..16), vertex tag=1 (16), vertex sid:u16 (17..19).
    let mut zero_vs_frame = good_frame.clone();
    assert_eq!(zero_vs_frame[16], 1);
    assert_eq!(u16::from_le_bytes([zero_vs_frame[17], zero_vs_frame[18]]), 1);
    zero_vs_frame[17] = 0;
    zero_vs_frame[18] = 0;
    assert!(
        Request::decode_frame(&zero_vs_frame).is_err(),
        "ShaderRef::decode must reject vertex SystemShaderId(0)"
    );
    // Fragment option tag=1 (19), fragment ShaderRef tag=1 (20), fragment sid:u16 (21..23).
    let mut zero_fs_frame = good_frame;
    assert_eq!(zero_fs_frame[19], 1);
    assert_eq!(zero_fs_frame[20], 1);
    assert_eq!(u16::from_le_bytes([zero_fs_frame[21], zero_fs_frame[22]]), 2);
    zero_fs_frame[21] = 0;
    zero_fs_frame[22] = 0;
    assert!(
        Request::decode_frame(&zero_fs_frame).is_err(),
        "ShaderRef::decode must reject fragment SystemShaderId(0)"
    );

    // --- BUG-3f: non-finite RenderPass clear values rejected ---
    for bad_clear in [
        [f32::NAN, 0.0, 0.0, 1.0],
        [0.0, f32::INFINITY, 0.0, 1.0],
        [0.0, 0.0, f32::NEG_INFINITY, 1.0],
        [0.0, 0.0, 0.0, f32::NAN],
    ] {
        let mut v = validator_with_basic_resources();
        let res = v.validate(&Request::RenderPass {
            pass: Box::new(PassDesc {
                pipeline: 1,
                shadow: 1,
                clear: bad_clear,
                frame_constants: vec![],
                depth_prepass: vec![],
                draws: vec![],
                show: None,
                lights: None,
                far_shadows: [None, None],
            }),
        });
        assert!(res.is_err(), "non-finite clear {bad_clear:?} must fail");
        assert!(v.is_poisoned());
    }
    // Positive control: finite clear values (including -0.0 and negative finite) succeed.
    let mut v = validator_with_basic_resources();
    v.validate(&Request::RenderPass {
        pass: Box::new(PassDesc {
            pipeline: 1,
            shadow: 1,
            clear: [-0.0, 0.5, -1.0, 1.0],
            frame_constants: vec![],
            depth_prepass: vec![],
            draws: vec![],
            show: None,
            lights: None,
            far_shadows: [None, None],
        }),
    })
    .expect("finite clear colour must succeed");
}

#[test]
fn hmac_sha256_rfc4231_and_shader_attestation() {
    // RFC 4231 Test Case 1: key = 20 bytes of 0x0b, data = "Hi There"
    let tag1 = hmac_sha256(&[0x0bu8; 20], b"Hi There");
    let exp1: [u8; 32] = [
        0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53, 0x5c, 0xa8, 0xaf, 0xce, 0xaf, 0x0b,
        0xf1, 0x2b, 0x88, 0x1d, 0xc2, 0x00, 0xc9, 0x83, 0x3d, 0xa7, 0x26, 0xe9, 0x37, 0x6c,
        0x2e, 0x32, 0xcf, 0xf7,
    ];
    assert_eq!(tag1, exp1);

    // RFC 4231 Test Case 2: key = "Jefe", data = "what do ya want for nothing?"
    let tag2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
    let exp2: [u8; 32] = [
        0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
        0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
        0x64, 0xec, 0x38, 0x43,
    ];
    assert_eq!(tag2, exp2);

    // RFC 4231 Test Case 6 (key > 64-byte block): 131 bytes of 0xaa
    let tag6 = hmac_sha256(
        &[0xaau8; 131],
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    let exp6: [u8; 32] = [
        0x60, 0xe4, 0x31, 0x59, 0x1e, 0xe0, 0xb6, 0x7f, 0x0d, 0x8a, 0x26, 0xaa, 0xcb, 0xf5,
        0xb7, 0x7f, 0x8e, 0x0b, 0xc6, 0x21, 0x37, 0x28, 0xc5, 0x14, 0x05, 0x46, 0x04, 0x0f,
        0x0e, 0xe3, 0x7f, 0x54,
    ];
    assert_eq!(tag6, exp6);

    let key = [0x42u8; ATTESTATION_KEY_BYTES];
    let other_key = [0x99u8; ATTESTATION_KEY_BYTES];
    let mut cs = make_valid_fs(ShaderTarget::Gfx1036, DEFAULT_MRT_REMAP, false);
    // Unsigned (all-zero) MAC must fail verification.
    assert!(matches!(
        cs.verify_attestation(&key),
        Err(ProtoError::ChecksumMismatch(_))
    ));

    cs.sign(&key).expect("sign compiled shader");
    cs.verify_attestation(&key)
        .expect("signed shader must verify with matching key");

    // Round-trip over wire preserves attestation MAC.
    let encoded = cs.encode_bytes().expect("encode");
    let decoded = CompiledShader::decode_bytes(&encoded).expect("decode");
    assert_eq!(decoded.attestation_mac, cs.attestation_mac);
    decoded
        .verify_attestation(&key)
        .expect("decoded shader must still verify");

    // Wrong key fails.
    assert!(matches!(
        decoded.verify_attestation(&other_key),
        Err(ProtoError::ChecksumMismatch(_))
    ));

    // Forged ISA with valid recomputed code_sha256 still fails HMAC verification.
    let mut forged = decoded.clone();
    forged.code[0] ^= 0x0000_0001;
    forged.manifest.code_sha256 = compute_code_sha256(&forged.code);
    forged
        .validate(Some(ShaderTarget::Gfx1036))
        .expect("forged shader has valid sha256 and manifest");
    assert!(
        matches!(
            forged.verify_attestation(&key),
            Err(ProtoError::ChecksumMismatch(_))
        ),
        "forged ISA with recomputed code_sha256 must fail HMAC attestation"
    );

    // Tampered manifest field (e.g. vgprs) fails HMAC verification.
    let mut bad_manifest = decoded.clone();
    bad_manifest.manifest.vgprs += 4;
    assert!(matches!(
        bad_manifest.verify_attestation(&key),
        Err(ProtoError::ChecksumMismatch(_))
    ));

    // Stripped copy zeroes MAC for persistent boot-independent disk cache.
    let stripped = decoded.without_attestation();
    assert_eq!(stripped.attestation_mac, [0u8; ATTESTATION_MAC_BYTES]);
    assert_eq!(
        stripped.encode_unauthenticated_bytes().unwrap(),
        decoded.encode_unauthenticated_bytes().unwrap()
    );
}

#[test]
fn compile_ipc_trailing_eof_retries_eintr() {
    struct EintrAtEofReader {
        data: Vec<u8>,
        pos: usize,
        interrupted_once: bool,
    }
    impl std::io::Read for EintrAtEofReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos < self.data.len() {
                let n = (self.data.len() - self.pos).min(buf.len());
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }
            if !self.interrupted_once {
                self.interrupted_once = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "simulated EINTR at EOF",
                ));
            }
            Ok(0)
        }
    }

    let req = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Fragment,
        vertex_attrs: vec![],
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vec![0x0723_0203, 0x0001_0000, 0, 1, 0],
    };
    let req_bytes = encode_compile_request(&req).expect("encode req");
    let mut r1 = EintrAtEofReader {
        data: req_bytes,
        pos: 0,
        interrupted_once: false,
    };
    let got_req = read_compile_request(&mut r1).expect("read_compile_request must retry EINTR");
    assert_eq!(got_req, req);
    assert!(r1.interrupted_once);

    let resp = CompileResponse::Err("synthetic".into());
    let resp_bytes = encode_compile_response(&resp).expect("encode resp");
    let mut r2 = EintrAtEofReader {
        data: resp_bytes,
        pos: 0,
        interrupted_once: false,
    };
    let got_resp =
        read_compile_response(&mut r2).expect("read_compile_response must retry EINTR");
    assert_eq!(got_resp, resp);
    assert!(r2.interrupted_once);
}

#[test]
fn target_budget_and_render_scale_wire_and_validator() {
    // 1. Round-trip GetTargetBudget, SetRenderScale, and Response::TargetBudget.
    let req_get = Request::GetTargetBudget;
    let get_frame = req_get.encode_frame().expect("encode GetTargetBudget");
    assert_eq!(Request::decode_frame(&get_frame).expect("decode"), req_get);

    let req_scale = Request::SetRenderScale {
        render_width: 960,
        render_height: 540,
    };
    let scale_frame = req_scale.encode_frame().expect("encode SetRenderScale");
    assert_eq!(
        Request::decode_frame(&scale_frame).expect("decode"),
        req_scale
    );

    for bias in [
        QualityBias::Fidelity,
        QualityBias::Balanced,
        QualityBias::Responsive,
        QualityBias::Fixed,
    ] {
        for tier in [
            ThermalTier::Nominal,
            ThermalTier::Warm,
            ThermalTier::Throttling,
            ThermalTier::Critical,
        ] {
            let resp = Response::TargetBudget {
                budget: TargetBudget {
                    target_frame_us: 16_667,
                    quality_bias: bias,
                    thermal_tier: tier,
                },
            };
            let frame = resp.encode_frame().expect("encode TargetBudget");
            assert_eq!(Response::decode_frame(&frame).expect("decode"), resp);
        }
    }

    // 2. Hostile tag rejection on wire bytes for QualityBias and ThermalTier.
    let mut bad_bias = Response::TargetBudget {
        budget: TargetBudget::default(),
    }
    .encode_frame()
    .expect("encode");
    // Layout: 12B header + 4B target_frame_us + 1B bias + 1B thermal_tier.
    assert_eq!(bad_bias.len(), 18);
    bad_bias[16] = 4;
    assert!(matches!(
        Response::decode_frame(&bad_bias),
        Err(ProtoError::InvalidTag {
            what: "QualityBias",
            value: 4
        })
    ));

    let mut bad_tier = Response::TargetBudget {
        budget: TargetBudget::default(),
    }
    .encode_frame()
    .expect("encode");
    bad_tier[17] = 99;
    assert!(matches!(
        Response::decode_frame(&bad_tier),
        Err(ProtoError::InvalidTag {
            what: "ThermalTier",
            value: 99
        })
    ));

    // Truncated / trailing payloads fail cleanly.
    assert!(Response::decode_frame(&bad_tier[..17]).is_err());
    let mut trailing = scale_frame.clone();
    trailing.push(0);
    assert!(Request::decode_frame(&trailing).is_err());

    // Over-cap target_frame_us (> 1_000_000 us) is rejected on both encode and decode.
    let over_cap = Response::TargetBudget {
        budget: TargetBudget {
            target_frame_us: 1_000_001,
            quality_bias: QualityBias::Balanced,
            thermal_tier: ThermalTier::Nominal,
        },
    };
    assert!(matches!(
        over_cap.encode_frame(),
        Err(ProtoError::CapExceeded {
            what: "TargetBudget.target_frame_us",
            ..
        })
    ));
    let mut bad_us = Response::TargetBudget {
        budget: TargetBudget::default(),
    }
    .encode_frame()
    .expect("encode");
    bad_us[12..16].copy_from_slice(&1_000_001u32.to_le_bytes());
    assert!(matches!(
        Response::decode_frame(&bad_us),
        Err(ProtoError::CapExceeded {
            what: "TargetBudget.target_frame_us",
            ..
        })
    ));

    // 3. Pre-handshake rejection poisons validator.
    let mut pre = SessionValidator::new(ValidatorConfig::default());
    assert!(pre.validate(&Request::GetTargetBudget).is_err());
    assert!(pre.is_poisoned());

    let mut pre2 = SessionValidator::new(ValidatorConfig::default());
    assert!(pre2
        .validate(&Request::SetRenderScale {
            render_width: 64,
            render_height: 64,
        })
        .is_err());
    assert!(pre2.is_poisoned());

    // 4. Post-handshake valid scale updates render_extent, out-of-bounds poisons session.
    let mut v = SessionValidator::new(ValidatorConfig::default());
    v.validate(&Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 320,
        height: 180,
        flags: 0,
    })
    .expect("handshake");
    assert_eq!(v.render_extent(), (320, 180));
    v.validate(&Request::GetTargetBudget)
        .expect("GetTargetBudget");
    v.validate(&Request::SetRenderScale {
        render_width: 224,
        render_height: 126,
    })
    .expect("in-bounds SetRenderScale");
    assert_eq!(v.render_extent(), (224, 126));

    for (rw, rh) in [
        (0, 180),
        (320, 0),
        (321, 180),
        (320, 181),
        (u32::MAX, 180),
        (320, u32::MAX),
    ] {
        let mut bad = SessionValidator::new(ValidatorConfig::default());
        bad.validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 320,
            height: 180,
            flags: 0,
        })
        .expect("handshake");
        assert!(
            bad.validate(&Request::SetRenderScale {
                render_width: rw,
                render_height: rh,
            })
            .is_err(),
            "SetRenderScale({rw}, {rh}) must be rejected"
        );
        assert!(bad.is_poisoned());
    }
}

#[test]
fn target_budget_sealed_tail_roundtrip_and_rejects_malformed() {
    use atrium_gpu_native_proto::{
        ATTESTATION_KEY_GEN_BUDGET_BYTES, ATTESTATION_KEY_GEN_BYTES, MAX_TARGET_FRAME_US,
    };

    assert_eq!(ATTESTATION_KEY_GEN_BUDGET_BYTES, 48);
    assert_eq!(ATTESTATION_KEY_GEN_BUDGET_BYTES, ATTESTATION_KEY_GEN_BYTES + 8);

    let budget = TargetBudget {
        target_frame_us: 8_333,
        quality_bias: QualityBias::Responsive,
        thermal_tier: ThermalTier::Warm,
    };
    let tail = budget.encode_sealed_tail().expect("encode sealed tail");
    assert_eq!(&tail[0..4], &8_333u32.to_le_bytes());
    assert_eq!(tail[4], QualityBias::Responsive as u8);
    assert_eq!(tail[5], ThermalTier::Warm as u8);
    assert_eq!(&tail[6..8], &[0, 0]);
    assert_eq!(TargetBudget::decode_sealed_tail(&tail).expect("decode"), budget);

    // Reject target_frame_us > MAX_TARGET_FRAME_US on both encode and decode.
    let over = TargetBudget {
        target_frame_us: MAX_TARGET_FRAME_US + 1,
        quality_bias: QualityBias::Balanced,
        thermal_tier: ThermalTier::Nominal,
    };
    assert!(over.encode_sealed_tail().is_err());
    let mut bad_us = tail;
    bad_us[0..4].copy_from_slice(&(MAX_TARGET_FRAME_US + 1).to_le_bytes());
    assert!(TargetBudget::decode_sealed_tail(&bad_us).is_err());

    // Reject invalid QualityBias tag.
    let mut bad_bias = tail;
    bad_bias[4] = 4;
    assert!(TargetBudget::decode_sealed_tail(&bad_bias).is_err());

    // Reject invalid ThermalTier tag.
    let mut bad_thermal = tail;
    bad_thermal[5] = 4;
    assert!(TargetBudget::decode_sealed_tail(&bad_thermal).is_err());

    // Reject non-zero reserved bytes.
    let mut bad_res6 = tail;
    bad_res6[6] = 1;
    assert!(TargetBudget::decode_sealed_tail(&bad_res6).is_err());
    let mut bad_res7 = tail;
    bad_res7[7] = 0x80;
    assert!(TargetBudget::decode_sealed_tail(&bad_res7).is_err());
}

#[test]
fn set_visbuf_roundtrip_and_validation() {
    use atrium_gpu_native_proto::{Opcode, CAP_VISBUF};

    assert_eq!(CAP_VISBUF, 1 << 5);
    assert_eq!(Opcode::SetVisbuf as u16, 0x0017);
    assert_eq!(Opcode::from_u16(0x0017).expect("opcode"), Opcode::SetVisbuf);
    assert!(Opcode::SetVisbuf.is_request());

    for enabled in [false, true] {
        let req = Request::SetVisbuf { enabled };
        let frame = req.encode_frame().expect("encode SetVisbuf");
        let decoded = Request::decode_frame(&frame).expect("decode SetVisbuf");
        assert_eq!(decoded, req);
    }

    // Reject non-boolean payload byte (> 1) and trailing bytes.
    let mut bad_bool = Request::SetVisbuf { enabled: true }
        .encode_frame()
        .expect("encode");
    *bad_bool.last_mut().unwrap() = 2;
    assert!(Request::decode_frame(&bad_bool).is_err());
    assert!(Request::decode_payload(Opcode::SetVisbuf, &[1, 0]).is_err());
    assert!(Request::decode_payload(Opcode::SetVisbuf, &[]).is_err());

    // Pre-handshake SetVisbuf is rejected and poisons the session.
    let mut pre = SessionValidator::new(ValidatorConfig::default());
    assert!(pre.validate(&Request::SetVisbuf { enabled: true }).is_err());
    assert!(pre.is_poisoned());

    // Post-handshake SetVisbuf toggles cleanly before Shutdown, rejected after Shutdown.
    let mut v = SessionValidator::new(ValidatorConfig::default());
    v.validate(&Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 128,
        height: 128,
        flags: 0,
    })
    .expect("handshake");
    v.validate(&Request::SetVisbuf { enabled: true })
        .expect("enable visbuf");
    v.validate(&Request::SetVisbuf { enabled: false })
        .expect("disable visbuf");
    v.validate(&Request::Shutdown).expect("shutdown");
    assert!(v.validate(&Request::SetVisbuf { enabled: true }).is_err());
    assert!(v.is_poisoned());
}

#[test]
fn lookup_shader_and_cached_source_roundtrip_and_validation() {
    use atrium_gpu_native_proto::{
        vertex_attrs_for_pipeline, vertex_layout_hash, Opcode, ShaderRef, ShaderStage,
        CAP_SHADER_SOURCE_CACHE, DEFAULT_MRT_REMAP, ERR_SHADER_CACHE_MISS,
        SHADER_CACHE_COMPILER_VERSION,
    };

    assert_eq!(CAP_SHADER_SOURCE_CACHE, 1 << 6);
    assert_eq!(ERR_SHADER_CACHE_MISS, 6);
    assert_eq!(Opcode::LookupShader as u16, 0x0018);
    assert_eq!(Opcode::ReplyLookupShader as u16, 0x8018);

    let attrs = vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None).unwrap();
    let vhash = vertex_layout_hash(&attrs);
    let fhash = vertex_layout_hash(&[]);
    let src_vs = [0x11u8; 32];
    let src_fs = [0x22u8; 32];

    let req = Request::LookupShader {
        stage: ShaderStage::Vertex,
        source_spirv_sha256: src_vs,
        vertex_layout_hash: vhash,
        mrt_remap: DEFAULT_MRT_REMAP,
        compiler_version: SHADER_CACHE_COMPILER_VERSION,
    };
    let frame = req.encode_frame().expect("encode LookupShader");
    assert_eq!(Request::decode_frame(&frame).expect("decode LookupShader"), req);

    for hit in [false, true] {
        let resp = Response::LookupShader { hit };
        let rframe = resp.encode_frame().expect("encode ReplyLookupShader");
        assert_eq!(
            Response::decode_frame(&rframe).expect("decode ReplyLookupShader"),
            resp
        );
    }

    // PipelineCreateDesc with ShaderRef::CachedSource roundtrips and validates cleanly.
    let desc = PipelineCreateDesc {
        vertex: ShaderRef::CachedSource {
            source_spirv_sha256: src_vs,
            vertex_layout_hash: vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: SHADER_CACHE_COMPILER_VERSION,
        },
        fragment: Some(ShaderRef::CachedSource {
            source_spirv_sha256: src_fs,
            vertex_layout_hash: fhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: SHADER_CACHE_COMPILER_VERSION,
        }),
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
    let p_req = Request::LoadCompiledPipeline {
        id: 1,
        desc: Box::new(desc.clone()),
    };
    let p_frame = p_req.encode_frame().expect("encode LoadCompiledPipeline");
    assert_eq!(Request::decode_frame(&p_frame).expect("decode"), p_req);

    let mut v = SessionValidator::new(ValidatorConfig::default());
    v.validate(&Request::Handshake {
        client_version: PROTOCOL_VERSION,
        width: 64,
        height: 64,
        flags: 0,
    })
    .unwrap();
    v.validate(&req).expect("valid LookupShader");
    v.validate(&p_req).expect("valid CachedSource pipeline");

    // Reject compiler_version == 0 and vertex_layout_hash mismatch.
    let mut v_bad_ver = SessionValidator::new(ValidatorConfig::default());
    v_bad_ver
        .validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 64,
            flags: 0,
        })
        .unwrap();
    assert!(v_bad_ver
        .validate(&Request::LookupShader {
            stage: ShaderStage::Vertex,
            source_spirv_sha256: src_vs,
            vertex_layout_hash: vhash,
            mrt_remap: DEFAULT_MRT_REMAP,
            compiler_version: 0,
        })
        .is_err());
    assert!(v_bad_ver.is_poisoned());

    let mut v_bad_hash = SessionValidator::new(ValidatorConfig::default());
    v_bad_hash
        .validate(&Request::Handshake {
            client_version: PROTOCOL_VERSION,
            width: 64,
            height: 64,
            flags: 0,
        })
        .unwrap();
    let mut bad_desc = desc;
    bad_desc.vertex = ShaderRef::CachedSource {
        source_spirv_sha256: src_vs,
        vertex_layout_hash: [0x99u8; 32],
        mrt_remap: DEFAULT_MRT_REMAP,
        compiler_version: SHADER_CACHE_COMPILER_VERSION,
    };
    assert!(v_bad_hash
        .validate(&Request::LoadCompiledPipeline {
            id: 1,
            desc: Box::new(bad_desc),
        })
        .is_err());
    assert!(v_bad_hash.is_poisoned());
}

#[test]
fn compiler_build_hash_and_version_are_derived_from_compiler_sources() {
    use atrium_gpu_native_proto::{
        SHADER_CACHE_COMPILER_BUILD_HASH, SHADER_CACHE_COMPILER_VERSION,
    };

    assert_ne!(
        SHADER_CACHE_COMPILER_BUILD_HASH, [0u8; 32],
        "build-derived compiler hash must not be all zeros"
    );
    assert_ne!(
        SHADER_CACHE_COMPILER_VERSION, 0,
        "wire compiler_version must be non-zero"
    );
    let expected_raw = u32::from_le_bytes([
        SHADER_CACHE_COMPILER_BUILD_HASH[0],
        SHADER_CACHE_COMPILER_BUILD_HASH[1],
        SHADER_CACHE_COMPILER_BUILD_HASH[2],
        SHADER_CACHE_COMPILER_BUILD_HASH[3],
    ]);
    let expected_ver = if expected_raw == 0 { 1 } else { expected_raw };
    assert_eq!(SHADER_CACHE_COMPILER_VERSION, expected_ver);
}

