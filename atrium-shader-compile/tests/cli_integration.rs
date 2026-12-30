//! CLI integration tests for `atrium-shader-compile` (`--stdio`,
//! `--sandbox-check`, and `--aot-ludus`), including positive-control GPU-fd
//! inheritance checks. Zero external dev-dependencies.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use atrium_gpu_native_proto::{
    decode_compile_response, encode_compile_request, vertex_attrs_for_pipeline, AotArchive,
    CompileRequest, CompileResponse, ShaderStage, ShaderTarget, SystemShaderId, COMPILE_IPC_MAGIC,
    COMPILE_IPC_VERSION, DEFAULT_MRT_REMAP, MAX_COMPILE_REQUEST_BYTES,
};
use atrium_shader_compile::read_spirv_words;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_atrium-shader-compile")
}

fn ludus_shaders_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ludus-render/shaders")
}

fn unique_temp_path(label: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    std::env::temp_dir().join(format!("atrium-shader-compile-{pid}-{seq}-{label}"))
}

fn run_stdio_bytes(input: &[u8]) -> std::process::Output {
    let mut child = Command::new(bin_path())
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn atrium-shader-compile --stdio");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    child.wait_with_output().expect("wait for child")
}

#[test]
fn stdio_compiles_vs_fs_and_toon_for_both_targets() {
    let dir = ludus_shaders_dir();
    let vs_words = read_spirv_words(&dir.join("scene.vert.spv")).unwrap();
    let fs_words = read_spirv_words(&dir.join("scene.frag.spv")).unwrap();
    let toon_words = read_spirv_words(&dir.join("toon.surface.spv")).unwrap();
    let vs_attrs = vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None).unwrap();

    for target in [ShaderTarget::Gfx1036, ShaderTarget::Gfx12] {
        let cases = [
            (
                "scene.vert",
                CompileRequest {
                    target,
                    stage: ShaderStage::Vertex,
                    vertex_attrs: vs_attrs.clone(),
                    ps_primitive_id: false,
                    ps_wave64: false,
                    mrt_remap: DEFAULT_MRT_REMAP,
                    spirv_words: vs_words.clone(),
                },
            ),
            (
                "scene.frag",
                CompileRequest {
                    target,
                    stage: ShaderStage::Fragment,
                    vertex_attrs: vec![],
                    ps_primitive_id: false,
                    ps_wave64: matches!(target, ShaderTarget::Gfx12),
                    mrt_remap: DEFAULT_MRT_REMAP,
                    spirv_words: fs_words.clone(),
                },
            ),
            (
                "toon.surface",
                CompileRequest {
                    target,
                    stage: ShaderStage::Fragment,
                    vertex_attrs: vec![],
                    ps_primitive_id: false,
                    ps_wave64: matches!(target, ShaderTarget::Gfx12),
                    mrt_remap: DEFAULT_MRT_REMAP,
                    spirv_words: toon_words.clone(),
                },
            ),
        ];

        for (label, req) in cases {
            let encoded = encode_compile_request(&req).unwrap();
            let out = run_stdio_bytes(&encoded);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{label} ({target:?}) failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let resp = decode_compile_response(&out.stdout)
                .unwrap_or_else(|e| panic!("{label} ({target:?}) bad response: {e}"));
            match resp {
                CompileResponse::Ok(cs) | CompileResponse::OkGen { shader: cs, .. } => {
                    cs.validate(Some(target))
                        .unwrap_or_else(|e| panic!("{label} ({target:?}) invalid manifest: {e}"));
                    assert_eq!(cs.manifest.abi.gfx10, target.is_gfx10());
                }
                CompileResponse::Err(msg) => {
                    panic!("{label} ({target:?}) returned Err({msg})")
                }
            }
        }
    }
}

#[test]
fn stdio_rejects_malformed_truncated_oversized_and_mismatched_inputs() {
    let dir = ludus_shaders_dir();
    let vs_words = read_spirv_words(&dir.join("scene.vert.spv")).unwrap();
    let fs_words = read_spirv_words(&dir.join("scene.frag.spv")).unwrap();
    let vs_attrs = vertex_attrs_for_pipeline(32, Some(12), Some(20), false, None).unwrap();

    // 1. Empty stdin
    let out = run_stdio_bytes(&[]);
    assert_eq!(out.status.code(), Some(1), "empty stdin must exit 1");

    // 2. Bad magic
    let out = run_stdio_bytes(b"NOPE\x01\x00\x00\x00\x00\x00\x00\x00");
    assert_eq!(out.status.code(), Some(1), "bad magic must exit 1");

    // 3. Truncated SPIR-V (12 bytes = 3 words)
    let trunc_req = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Fragment,
        vertex_attrs: vec![],
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vec![0x0723_0203, 0x0001_0000, 0],
    };
    let out = run_stdio_bytes(&encode_compile_request(&trunc_req).unwrap());
    assert_eq!(out.status.code(), Some(1), "truncated SPIR-V must exit 1");

    // 4. Garbage SPIR-V words after magic
    let garbage_req = CompileRequest {
        target: ShaderTarget::Gfx12,
        stage: ShaderStage::Fragment,
        vertex_attrs: vec![],
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vec![0x0723_0203, 0xdead_beef, 0xffff_ffff, 0x1234_5678, 0, 0x0001_ffff],
    };
    let out = run_stdio_bytes(&encode_compile_request(&garbage_req).unwrap());
    assert_eq!(out.status.code(), Some(1), "garbage SPIR-V must exit 1");

    // 5. Oversized header len (> MAX_COMPILE_REQUEST_BYTES)
    let mut oversized_hdr = Vec::new();
    oversized_hdr.extend_from_slice(&COMPILE_IPC_MAGIC);
    oversized_hdr.extend_from_slice(&COMPILE_IPC_VERSION.to_le_bytes());
    oversized_hdr.extend_from_slice(&0u16.to_le_bytes());
    oversized_hdr.extend_from_slice(&((MAX_COMPILE_REQUEST_BYTES as u32) + 1).to_le_bytes());
    let out = run_stdio_bytes(&oversized_hdr);
    assert_eq!(out.status.code(), Some(1), "oversized request must exit 1");

    // 6. Stage mismatch (fragment SPIR-V sent as Vertex)
    let stage_mismatch = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Vertex,
        vertex_attrs: vs_attrs.clone(),
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: fs_words,
    };
    let out = run_stdio_bytes(&encode_compile_request(&stage_mismatch).unwrap());
    assert_eq!(out.status.code(), Some(1), "stage mismatch must exit 1");

    // 7. Missing required VS attribute (empty attrs for scene.vert.spv)
    let missing_attr = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Vertex,
        vertex_attrs: vec![],
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vs_words.clone(),
    };
    let out = run_stdio_bytes(&encode_compile_request(&missing_attr).unwrap());
    assert_eq!(out.status.code(), Some(1), "missing VS attribute must exit 1");

    // 8. gs_prim_export = true (ps_primitive_id = true) on Gfx1036 is unsupported
    let bad_prim_export = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Vertex,
        vertex_attrs: vs_attrs,
        ps_primitive_id: true,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: vs_words,
    };
    let out = run_stdio_bytes(&encode_compile_request(&bad_prim_export).unwrap());
    assert_eq!(
        out.status.code(),
        Some(1),
        "gs_prim_export on Gfx1036 must exit 1"
    );
}

#[test]
fn sandbox_check_denies_file_open() {
    let target = unique_temp_path("sandbox-target.txt");
    fs::write(&target, b"secret-data").expect("create temp file");

    let out = Command::new(bin_path())
        .arg("--sandbox-check")
        .arg(&target)
        .output()
        .expect("run --sandbox-check");

    let _ = fs::remove_file(&target);
    assert_eq!(
        out.status.code(),
        Some(0),
        "--sandbox-check must exit 0 on kernel EACCES/ECAPMODE, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[test]
fn sandbox_check_positive_control_detects_gpu_fd() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let probe = unique_temp_path("sandbox-probe.txt");
    fs::write(&probe, b"probe").expect("create probe file");

    // Create a file whose path contains "atrium-gpu0". Keep FD_CLOEXEC set in
    // the parent test process so parallel sibling tests never inherit it, and
    // clear FD_CLOEXEC only inside this child via `pre_exec`.
    let fake_gpu = unique_temp_path("atrium-gpu0");
    let f = File::create(&fake_gpu).expect("create fake gpu file");
    let raw_fd = f.as_raw_fd();

    let mut cmd = Command::new(bin_path());
    cmd.arg("--sandbox-check").arg(&probe);
    // SAFETY: `pre_exec` runs between `fork` and `exec` in the child only and
    // invokes async-signal-safe `fcntl(raw_fd, F_SETFD, 0)` on the live fd.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(raw_fd, libc::F_SETFD, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd
        .output()
        .expect("run --sandbox-check with inherited fake GPU fd");

    drop(f);
    let _ = fs::remove_file(&fake_gpu);
    let _ = fs::remove_file(&probe);

    assert_eq!(
        out.status.code(),
        Some(5),
        "inherited atrium-gpu0 fd must trigger exit code 5, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn aot_ludus_builds_and_roundtrips_both_targets() {
    let shaders_dir = ludus_shaders_dir();
    for (target_arg, expected_target) in [
        ("gfx1036", ShaderTarget::Gfx1036),
        ("gfx12", ShaderTarget::Gfx12),
    ] {
        let out_file = unique_temp_path(&format!("ludus-{target_arg}.atrium-aot"));
        let out = Command::new(bin_path())
            .arg("--aot-ludus")
            .arg("--shaders")
            .arg(&shaders_dir)
            .arg("--out")
            .arg(&out_file)
            .arg("--target")
            .arg(target_arg)
            .output()
            .expect("run --aot-ludus");

        assert_eq!(
            out.status.code(),
            Some(0),
            "--aot-ludus {target_arg} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );

        let raw = fs::read(&out_file).expect("read generated AOT archive");
        let _ = fs::remove_file(&out_file);

        let archive = AotArchive::decode(&raw).expect("decode generated AOT archive");
        archive.validate().expect("validate generated AOT archive");
        assert_eq!(archive.target, expected_target);
        assert_eq!(archive.entries.len(), 58);
        for id in 1..=58u16 {
            assert!(
                archive.get_by_id(SystemShaderId(id)).is_some(),
                "missing SystemShaderId({id}) in {target_arg} archive"
            );
        }
    }
}

#[test]
fn cli_zero_arg_stdio_with_hmac_attestation_signs_compiled_shader() {
    use std::os::unix::fs::PermissionsExt;
    let shaders_dir = ludus_shaders_dir();
    let words = read_spirv_words(&shaders_dir.join("depth.cut.frag.spv"))
        .expect("read depth.cut.frag.spv");
    let req = CompileRequest {
        target: ShaderTarget::Gfx1036,
        stage: ShaderStage::Fragment,
        vertex_attrs: vec![],
        ps_primitive_id: false,
        ps_wave64: false,
        mrt_remap: DEFAULT_MRT_REMAP,
        spirv_words: words,
    };
    let req_bytes = encode_compile_request(&req).expect("encode request");

    let key_path = unique_temp_path("attest-key.bin");
    let key = [0x5au8; 32];
    fs::write(&key_path, key).expect("write key");
    fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

    // Invoke with ZERO CLI arguments (matching portcullisd bundle entry launch).
    let mut child = Command::new(bin_path())
        .env("ATRIUM_SHADER_ATTEST_KEY_FILE", &key_path)
        .env("ATRIUM_SHADER_ATTEST_REQUIRED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn 0-arg atrium-shader-compile");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&req_bytes)
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait child");
    let _ = fs::remove_file(&key_path);

    assert_eq!(
        out.status.code(),
        Some(0),
        "0-arg stdio failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let resp = decode_compile_response(&out.stdout).expect("decode response");
    match resp {
        CompileResponse::Ok(cs) | CompileResponse::OkGen { shader: cs, .. } => {
            cs.validate(Some(ShaderTarget::Gfx1036)).expect("validate");
            cs.verify_attestation(&key)
                .expect("compiled shader must carry valid HMAC-SHA256 attestation");
            assert!(cs.manifest.ps_uses_kill);
        }
        CompileResponse::Err(msg) => panic!("unexpected compile error: {msg}"),
    }
}
