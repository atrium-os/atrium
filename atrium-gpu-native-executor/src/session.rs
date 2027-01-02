//! Hostile wire session loop shared identically by `--backend gpu` and `--backend cpu`.
//!
//! Security invariants:
//! - Reads the 12-byte header with clean-EOF detection, validates framing caps
//!   (`<= MAX_FRAME_BYTES`) BEFORE allocating any payload buffer, reads exact
//!   bytes into a private `Vec<u8>`, then decodes and validates.
//! - Enforces `SessionValidator` PLUS executor-level resolved VS→FS varying
//!   and `ps_primitive_id => gs_prim_export` compatibility across mixed
//!   `SystemAot` / `Compiled` shader pairs.
//! - Fail-closed: on ANY framing, decode, validation, shader, or backend error,
//!   poisons the session, best-effort writes a UTF-8-safely truncated
//!   `Response::Error`, flushes, and immediately closes the session (never
//!   reads another frame).
//! - Always logs `isa-cache: hits_mem=...` on stderr when the session exits.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

use atrium_gpu_native_proto::fdpass::send_share_fd;
use atrium_gpu_native_proto::{
    decode_header, write_response, AotArchive, CompiledShader, ProtoError, Request, Response,
    SessionValidator, ShaderRef, ShaderStage, ShaderTarget, SystemShaderId, ValidatorConfig,
    ATTESTATION_KEY_BYTES, FRAME_HEADER_BYTES, MAX_FRAME_BYTES, MAX_STRING_BYTES, PROTOCOL_VERSION,
};

use crate::cache::ExecutorShaderCache;
use crate::{Backend, BackendError, ResolvedPipeline};

/// Result status returned when a wire session ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Client sent `Request::Shutdown` or closed cleanly at a frame boundary.
    CleanExit,
    /// Session was poisoned and terminated immediately due to a protocol/backend error.
    Poisoned(String),
}

/// Session configuration shared across transports.
pub struct SessionContext<'a> {
    /// Optional pre-loaded read-only AOT archive (verified before confinement).
    pub aot: Option<&'a AotArchive>,
    /// Executor-owned validated shader binary cache.
    pub cache: &'a ExecutorShaderCache,
    /// Whether to emit the `isa-cache:` line to stderr on session exit.
    pub log_cache_stats: bool,
    /// Optional per-boot 32-byte HMAC-SHA256 key shared with `atrium-shader-compile`
    /// to authenticate wire-relayed `ShaderRef::Compiled` / `CompiledGen` binaries.
    pub attestation_key: Option<&'a [u8; ATTESTATION_KEY_BYTES]>,
    /// Generation counter for `attestation_key` (`0` = legacy 32-byte key memfd;
    /// `>= 1` = generation-tagged 40-byte memfd minted by `gpu-brokerd`).
    pub attestation_key_gen: u64,
    /// When `true` (always on `--backend gpu`), reject any `ShaderRef::Compiled`
    /// or `CompiledGen` if `attestation_key` is absent or verification fails.
    pub require_attestation: bool,
}

/// Run a hostile wire session over a Unix stream socket (`SCM_RIGHTS` enabled).
pub fn serve_unix_stream<B: Backend>(
    stream: UnixStream,
    backend: &mut B,
    ctx: &SessionContext<'_>,
) -> SessionOutcome {
    let sock_fd = stream.as_raw_fd();
    let mut reader = match stream.try_clone() {
        Ok(r) => r,
        Err(e) => return SessionOutcome::Poisoned(format!("UnixStream::try_clone failed: {e}")),
    };
    let mut writer = stream;
    serve_rw(&mut reader, &mut writer, Some(sock_fd), backend, ctx)
}

/// Run a hostile wire session over arbitrary `Read` + `Write` streams.
///
/// Pass `share_sock_fd = Some(fd)` only when `writer` is a Unix domain socket
/// capable of `SCM_RIGHTS` descriptor passing (`ExportShare`).
pub fn serve_rw<R: Read, W: Write, B: Backend>(
    reader: &mut R,
    writer: &mut W,
    share_sock_fd: Option<RawFd>,
    backend: &mut B,
    ctx: &SessionContext<'_>,
) -> SessionOutcome {
    struct StatsLogGuard<'a> {
        cache: &'a ExecutorShaderCache,
        enabled: bool,
    }
    impl Drop for StatsLogGuard<'_> {
        fn drop(&mut self) {
            if self.enabled {
                eprintln!("{}", self.cache.format_stats_line());
            }
        }
    }
    let _log_guard = StatsLogGuard {
        cache: ctx.cache,
        enabled: ctx.log_cache_stats,
    };

    let target = backend.shader_target();
    let transport_supports_fdpass = share_sock_fd.is_some();
    let caps_flags = backend.caps_flags(transport_supports_fdpass)
        | atrium_gpu_native_proto::CAP_SHADER_SOURCE_CACHE;
    let supports_show = (caps_flags & atrium_gpu_native_proto::CAP_SHOW) != 0;
    let supports_export_share = (caps_flags & atrium_gpu_native_proto::CAP_EXPORT_SHARE) != 0;

    let mut aot_map: HashMap<SystemShaderId, atrium_gpu_native_proto::AotCatalogEntry> =
        HashMap::new();
    let aot_catalog = if let Some(archive) = ctx.aot {
        let cat = archive.catalog();
        for entry in &cat {
            aot_map.insert(entry.id, entry.clone());
        }
        cat
    } else {
        Vec::new()
    };

    let mut validator = SessionValidator::new(ValidatorConfig {
        expected_target: Some(target),
        supports_show,
        supports_export_share,
        aot_catalog: aot_map,
    });

    loop {
        if validator.is_poisoned() {
            return SessionOutcome::Poisoned("session already poisoned".into());
        }

        // 1. Read 12-byte header, distinguishing clean EOF (0 bytes) from truncated header.
        let hdr_bytes = match read_header_or_eof(reader) {
            Ok(Some(b)) => b,
            Ok(None) => return SessionOutcome::CleanExit,
            Err(e) => {
                return fail_and_close(writer, 1, &e.to_string());
            }
        };

        // 2. Validate header & pre-allocation cap BEFORE allocating payload buffer.
        let hdr = match decode_header(&hdr_bytes) {
            Ok(h) => h,
            Err(e) => {
                return fail_and_close(writer, 1, &e.to_string());
            }
        };
        if !hdr.op.is_request() {
            return fail_and_close(writer, 1, "received non-request opcode from client");
        }

        // 3. Copy-first read of exact payload bytes into a private Vec<u8>.
        let mut payload = vec![0u8; hdr.len as usize];
        if let Err(e) = read_exact_retry(reader, &mut payload) {
            return fail_and_close(writer, 1, &format!("truncated frame payload: {e}"));
        }

        // 4. Decode request strictly from private buffer.
        let req = match Request::decode_payload(hdr.op, &payload) {
            Ok(r) => r,
            Err(e) => {
                return fail_and_close(writer, 1, &e.to_string());
            }
        };

        // 5. Strict state-machine validation (capture prev_max_pipeline_id for
        //    non-fatal rollback if LoadCompiledPipeline hits ERR_HMAC_GENERATION_STALE).
        let prev_max_pipeline_id = validator.max_pipeline_id();
        if let Err(e) = validator.validate(&req) {
            return fail_and_close(writer, 2, &e.to_string());
        }

        // 6. Execute validated request.
        match req {
            Request::Handshake { width, height, .. } => {
                if let Err(e) = backend.init_surface(width, height) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                let resp = Response::Handshake {
                    server_version: PROTOCOL_VERSION,
                    shader_target: target,
                    caps_flags,
                    width,
                    height,
                    adapter_name: truncate_utf8(backend.adapter_name(), MAX_STRING_BYTES),
                    timestamp_info: backend.timestamp_info(),
                    max_frame_bytes: MAX_FRAME_BYTES as u32,
                    aot_catalog: aot_catalog.clone(),
                };
                if let Err(e) = send_response(writer, &resp) {
                    return SessionOutcome::Poisoned(format!("write Handshake reply failed: {e}"));
                }
            }
            Request::CreateBuffer {
                id,
                usage,
                total_bytes,
                data,
            } => {
                if let Err(e) = backend.create_buffer(id, usage, total_bytes, &data) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::WriteBuffer { id, offset, data } => {
                if let Err(e) = backend.write_buffer(id, offset, &data) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::DestroyBuffer { id } => {
                if let Err(e) = backend.destroy_buffer(id) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::CreateTexture {
                id,
                plain,
                levels,
                data,
            } => {
                if let Err(e) = backend.create_texture(id, plain, &levels, &data) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::UploadTextureChunk { id, offset, data } => {
                if let Err(e) = backend.upload_texture_chunk(id, offset, &data) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::CreateTextureGroup { id, members } => {
                if let Err(e) = backend.create_texture_group(id, members) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::DestroyTexture { id } => {
                if let Err(e) = backend.destroy_texture(id) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::CreateShadowTarget { id, side } => {
                if let Err(e) = backend.create_shadow_target(id, side) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::LoadCompiledPipeline { id, desc } => {
                let resolved = match resolve_and_validate_pipeline_gen(
                    *desc,
                    ctx.aot,
                    ctx.cache,
                    target,
                    ctx.attestation_key,
                    ctx.attestation_key_gen,
                    ctx.require_attestation,
                ) {
                    Ok(r) => r,
                    Err(e) if e.is_hmac_generation_stale() || e.is_shader_cache_miss() => {
                        validator.rollback_pipeline(id, prev_max_pipeline_id);
                        let resp = Response::Error {
                            code: e.code,
                            message: truncate_utf8(&e.message, MAX_STRING_BYTES),
                        };
                        if let Err(we) = send_response(writer, &resp) {
                            return SessionOutcome::Poisoned(format!(
                                "write non-fatal pipeline error reply failed: {we}"
                            ));
                        }
                        continue;
                    }
                    Err(e) => {
                        return fail_and_close(writer, e.code, &e.message);
                    }
                };
                if let Err(e) = backend.load_pipeline(id, resolved) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::MakeReady { pipelines, showing } => match backend.make_ready(&pipelines, showing)
            {
                Ok(pipelines_made) => {
                    if let Err(e) = send_response(writer, &Response::MakeReady { pipelines_made }) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::SetReadback { mode } => {
                if let Err(e) = backend.set_readback(mode) {
                    return fail_and_close(writer, e.code, &e.message);
                }
                if let Err(e) = send_response(writer, &Response::Ok) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::RenderPass { pass } => match backend.render_pass(&pass) {
                Ok((last_scene_us, pipelines_made)) => {
                    let resp = Response::RenderPass {
                        last_scene_us,
                        pipelines_made,
                    };
                    if let Err(e) = send_response(writer, &resp) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::ReadColour {
                start_row,
                row_count,
            } => match backend.read_colour(start_row, row_count) {
                Ok(s) => {
                    let resp = Response::ReadColour {
                        start_row: s.start_row,
                        row_count: s.row_count,
                        row_stride_bytes: s.row_stride_bytes,
                        data: s.data,
                    };
                    if let Err(e) = send_response(writer, &resp) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::ReadVisibility {
                start_row,
                row_count,
            } => match backend.read_visibility(start_row, row_count) {
                Ok(s) => {
                    let resp = Response::ReadVisibility {
                        start_row: s.start_row,
                        row_count: s.row_count,
                        row_stride_bytes: s.row_stride_bytes,
                        data: s.data,
                    };
                    if let Err(e) = send_response(writer, &resp) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::ReadShown {
                start_row,
                row_count,
            } => match backend.read_shown(start_row, row_count) {
                Ok(s) => {
                    let resp = Response::ReadShown {
                        start_row: s.start_row,
                        row_count: s.row_count,
                        row_stride_bytes: s.row_stride_bytes,
                        data: s.data,
                    };
                    if let Err(e) = send_response(writer, &resp) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::ExportShare { target: share_tgt } => {
                match backend.export_share(share_tgt, transport_supports_fdpass) {
                    Ok(exp) => {
                        let has_fd = exp.fd.is_some() && share_sock_fd.is_some();
                        let resp = Response::ExportShare {
                            width: exp.width,
                            height: exp.height,
                            stride_bytes: exp.stride_bytes,
                            size_bytes: exp.size_bytes,
                            format: exp.format,
                            has_fd,
                        };
                        if let Err(e) = send_response(writer, &resp) {
                            return SessionOutcome::Poisoned(format!(
                                "write ExportShare reply failed: {e}"
                            ));
                        }
                        if has_fd {
                            if let (Some(fd), Some(sock_fd)) = (exp.fd, share_sock_fd) {
                                if let Err(e) = send_share_fd(sock_fd, fd.as_raw_fd()) {
                                    return SessionOutcome::Poisoned(format!(
                                        "send_share_fd failed: {e}"
                                    ));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        return fail_and_close(writer, e.code, &e.message);
                    }
                }
            }
            Request::SetTiming {
                enabled,
                calibrate_gpu,
            } => match backend.set_timing(enabled, calibrate_gpu) {
                Ok(timestamp_info) => {
                    if let Err(e) = send_response(writer, &Response::SetTiming { timestamp_info }) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::GetTiming => {
                let snap = backend.get_timing();
                let resp = Response::GetTiming {
                    cpu_parts: snap.cpu_parts,
                    gpu_parts: snap.gpu_parts,
                    timestamp_info: snap.timestamp_info,
                    last_scene_us: snap.last_scene_us,
                    pipelines_made: snap.pipelines_made,
                };
                if let Err(e) = send_response(writer, &resp) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::GetTargetBudget => {
                let budget = backend.get_target_budget();
                if let Err(e) = send_response(writer, &Response::TargetBudget { budget }) {
                    return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                }
            }
            Request::SetRenderScale {
                render_width,
                render_height,
            } => match backend.set_render_scale(render_width, render_height) {
                Ok(()) => {
                    if let Err(e) = send_response(writer, &Response::Ok) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::SetVisbuf { enabled } => match backend.set_visbuf(enabled) {
                Ok(()) => {
                    if let Err(e) = send_response(writer, &Response::Ok) {
                        return SessionOutcome::Poisoned(format!("write reply failed: {e}"));
                    }
                }
                Err(e) => {
                    return fail_and_close(writer, e.code, &e.message);
                }
            },
            Request::LookupShader {
                stage,
                source_spirv_sha256,
                vertex_layout_hash,
                mrt_remap,
                compiler_version: _,
            } => {
                // Always key by this executor's own compiler build hash rather than the
                // client's wire compiler_version hint so apps built from another tree/SDK
                // still hit the on-disk shader cache.
                let hit = ctx
                    .cache
                    .lookup_by_source(
                        target,
                        stage,
                        &source_spirv_sha256,
                        &vertex_layout_hash,
                        mrt_remap,
                    )
                    .is_some();
                if let Err(e) = send_response(writer, &Response::LookupShader { hit }) {
                    return SessionOutcome::Poisoned(format!("write LookupShader reply failed: {e}"));
                }
            }
            Request::Shutdown => {
                let _ = send_response(writer, &Response::Ok);
                return SessionOutcome::CleanExit;
            }
        }
    }
}

/// Resolve `ShaderRef::SystemAot`, `ShaderRef::Compiled`, `ShaderRef::CompiledGen`,
/// and `ShaderRef::CachedSource`, run unified cross-stage VS→FS varying and
/// `ps_primitive_id => gs_prim_export` validation (closing M3 handoff note #3),
/// and route validated compiled shaders through the executor-owned `ByteDiskCache`.
pub fn resolve_and_validate_pipeline(
    desc: atrium_gpu_native_proto::PipelineCreateDesc,
    aot: Option<&AotArchive>,
    cache: &ExecutorShaderCache,
    expected_target: ShaderTarget,
    attestation_key: Option<&[u8; ATTESTATION_KEY_BYTES]>,
    require_attestation: bool,
) -> Result<ResolvedPipeline, BackendError> {
    resolve_and_validate_pipeline_gen(
        desc,
        aot,
        cache,
        expected_target,
        attestation_key,
        0,
        require_attestation,
    )
}

/// Generation-aware variant of [`resolve_and_validate_pipeline`]: when a
/// `ShaderRef::CompiledGen` arrives with a non-matching `key_gen`, returns
/// non-fatal [`BackendError::hmac_generation_stale`] (`ERR_HMAC_GENERATION_STALE`)
/// before failing HMAC verification so a live session can reconnect cleanly.
pub fn resolve_and_validate_pipeline_gen(
    desc: atrium_gpu_native_proto::PipelineCreateDesc,
    aot: Option<&AotArchive>,
    cache: &ExecutorShaderCache,
    expected_target: ShaderTarget,
    attestation_key: Option<&[u8; ATTESTATION_KEY_BYTES]>,
    attestation_key_gen: u64,
    require_attestation: bool,
) -> Result<ResolvedPipeline, BackendError> {
    let vs = resolve_shader_ref(
        &desc.vertex,
        ShaderStage::Vertex,
        aot,
        cache,
        expected_target,
        attestation_key,
        attestation_key_gen,
        require_attestation,
    )?;
    let expected_attrs = atrium_gpu_native_proto::vertex_attrs_for_pipeline(
        desc.vertex_stride,
        desc.uv_offset,
        desc.normal_offset,
        desc.rows,
        desc.skin_offset,
    )
    .map_err(|e| BackendError::invalid(e.to_string()))?;
    if vs.manifest.abi.vertex_attributes != expected_attrs {
        return Err(BackendError::invalid(
            "resolved vertex shader attributes disagree with pipeline layout",
        ));
    }
    let fs = match &desc.fragment {
        Some(fref) => Some(resolve_shader_ref(
            fref,
            ShaderStage::Fragment,
            aot,
            cache,
            expected_target,
            attestation_key,
            attestation_key_gen,
            require_attestation,
        )?),
        None => None,
    };

    // Unified cross-stage VS->FS compatibility check (covers SystemAot, Compiled,
    // CompiledGen, and CachedSource in any combination).
    if let Some(ref frag) = fs {
        for &(loc, _) in &frag.manifest.ps_inputs {
            if !vs.manifest.vs_params.contains(&loc) {
                return Err(BackendError::invalid(
                    "fragment ps_inputs location missing from vertex vs_params",
                ));
            }
        }
        if frag.manifest.ps_primitive_id && !vs.manifest.gs_prim_export {
            return Err(BackendError::invalid(
                "fragment reads PrimitiveId but vertex does not set gs_prim_export",
            ));
        }
    }

    Ok(ResolvedPipeline {
        desc,
        vertex: vs,
        fragment: fs,
    })
}

fn resolve_shader_ref(
    sref: &ShaderRef,
    expected_stage: ShaderStage,
    aot: Option<&AotArchive>,
    cache: &ExecutorShaderCache,
    expected_target: ShaderTarget,
    attestation_key: Option<&[u8; ATTESTATION_KEY_BYTES]>,
    attestation_key_gen: u64,
    require_attestation: bool,
) -> Result<CompiledShader, BackendError> {
    match sref {
        ShaderRef::SystemAot(sid) => {
            let entry = aot
                .and_then(|a| a.get_by_id(*sid))
                .ok_or_else(|| BackendError::invalid("unknown SystemShaderId in AOT archive"))?;
            if entry.shader.manifest.stage != expected_stage {
                return Err(BackendError::invalid("AOT shader stage mismatch"));
            }
            if entry.shader.manifest.target != expected_target {
                return Err(BackendError::invalid("AOT shader target mismatch"));
            }
            // System AOT entries are served straight from the verified read-only archive.
            Ok(entry.shader.clone())
        }
        ShaderRef::Compiled(cs) => {
            cs.validate(Some(expected_target))
                .map_err(|e| BackendError::invalid(e.to_string()))?;
            if cs.manifest.stage != expected_stage {
                return Err(BackendError::invalid("compiled shader stage mismatch"));
            }
            match attestation_key {
                Some(key) => {
                    if attestation_key_gen != 0 {
                        return Err(BackendError::hmac_generation_stale(format!(
                            "untagged compiled shader cannot verify against key_gen={attestation_key_gen}; reconnect session"
                        )));
                    }
                    cs.verify_attestation(key).map_err(|_| {
                        BackendError::invalid(
                            "compiled shader failed per-boot HMAC-SHA256 attestation",
                        )
                    })?;
                }
                None if require_attestation => {
                    return Err(BackendError::invalid(
                        "compiled shader rejected: no per-boot attestation key configured",
                    ));
                }
                None => {}
            }
            let resolved = cache.lookup_or_store_compiled(cs, expected_target);
            if resolved.manifest.stage != expected_stage || resolved.manifest != cs.manifest {
                return Err(BackendError::invalid(
                    "cached shader manifest disagreed with validated wire shader",
                ));
            }
            Ok(resolved)
        }
        ShaderRef::CompiledGen { key_gen, shader: cs } => {
            cs.validate(Some(expected_target))
                .map_err(|e| BackendError::invalid(e.to_string()))?;
            if cs.manifest.stage != expected_stage {
                return Err(BackendError::invalid("compiled shader stage mismatch"));
            }
            match attestation_key {
                Some(key) => {
                    if *key_gen != attestation_key_gen {
                        return Err(BackendError::hmac_generation_stale(format!(
                            "shader HMAC key generation stale (shader key_gen={key_gen}, executor key_gen={attestation_key_gen}); reconnect session"
                        )));
                    }
                    cs.verify_attestation_with_gen(key, *key_gen).map_err(|_| {
                        BackendError::invalid(
                            "compiled shader failed generation-bound HMAC-SHA256 attestation",
                        )
                    })?;
                }
                None if require_attestation => {
                    return Err(BackendError::invalid(
                        "compiled shader rejected: no per-boot attestation key configured",
                    ));
                }
                None => {}
            }
            let resolved = cache.lookup_or_store_compiled(cs, expected_target);
            if resolved.manifest.stage != expected_stage || resolved.manifest != cs.manifest {
                return Err(BackendError::invalid(
                    "cached shader manifest disagreed with validated wire shader",
                ));
            }
            Ok(resolved)
        }
        ShaderRef::CachedSource {
            source_spirv_sha256,
            vertex_layout_hash,
            mrt_remap,
            compiler_version: _,
        } => {
            let resolved = cache
                .lookup_by_source(
                    expected_target,
                    expected_stage,
                    source_spirv_sha256,
                    vertex_layout_hash,
                    *mrt_remap,
                )
                .ok_or_else(|| {
                    BackendError::shader_cache_miss(
                        "executor source-hash shader cache miss; compile and upload CompiledShader",
                    )
                })?;
            Ok(resolved)
        }
    }
}

fn read_header_or_eof<R: Read>(reader: &mut R) -> Result<Option<[u8; FRAME_HEADER_BYTES]>, ProtoError> {
    let mut buf = [0u8; FRAME_HEADER_BYTES];
    let mut got = 0usize;
    while got < FRAME_HEADER_BYTES {
        match reader.read(&mut buf[got..]) {
            Ok(0) => {
                if got == 0 {
                    return Ok(None);
                }
                return Err(ProtoError::Truncated {
                    needed: FRAME_HEADER_BYTES,
                    remaining: got,
                });
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(ProtoError::Io(e.to_string())),
        }
    }
    Ok(Some(buf))
}

fn read_exact_retry<R: Read>(reader: &mut R, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match reader.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF in frame payload",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn send_response<W: Write>(writer: &mut W, resp: &Response) -> Result<(), ProtoError> {
    write_response(writer, resp)?;
    writer.flush()?;
    Ok(())
}

fn fail_and_close<W: Write>(writer: &mut W, code: u16, msg: &str) -> SessionOutcome {
    let safe_msg = truncate_utf8(msg, MAX_STRING_BYTES);
    let _ = send_response(
        writer,
        &Response::Error {
            code,
            message: safe_msg.clone(),
        },
    );
    SessionOutcome::Poisoned(safe_msg)
}

/// Truncate `s` cleanly on a UTF-8 character boundary to at most `max_bytes`.
pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
