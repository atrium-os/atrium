//! CLI entry point and pre-Capsicum single-threaded startup sequence for
//! `atrium-gpu-native-executor`.
//!
//! Startup ordering (strictly single-threaded before confinement):
//! 1. Parse argv0 & CLI flags (auto-detect jailed GPU mode when invoked as
//!    `atrium-gpu-native-executor` with 0 flags and a valid GPU char device).
//! 2. Initialize GPU `'A'` ABI objects from minted fd 3 / `ATRIUM_GPU_DEVICE_FD`
//!    (`--backend gpu`, FreeBSD only).
//! 3. Load and verify the read-only AOT archive (`--aot` / `ATRIUM_GPU_NATIVE_AOT`
//!    / optional bundle path).
//! 4. Bind Unix listener socket (`--listen <path>`).
//! 5. Close unexpected inherited fds `>= 3` while preserving `{gpu_fd, cache_fd, listener_fd}`.
//! 6. Adopt shader cache `dirfd` (`--cache-dir` / `ATRIUM_GPU_NATIVE_CACHE_FD` /
//!    jailed fd 4) and permanently call `cache.disable_path_fallback()`.
//! 7. Enter FreeBSD Capsicum confinement (`enter_capsicum` / `cap_enter` + `cap_getmode`).
//! 8. Run hostile wire session loop(s), always logging `isa-cache:` stats on exit.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, stdin, stdout, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use atrium_gpu_native_executor::cache::ExecutorShaderCache;
use atrium_gpu_native_executor::cpu_backend::CpuBackend;
#[cfg(target_os = "freebsd")]
use atrium_gpu_native_executor::gpu_backend::GpuBackend;
use atrium_gpu_native_executor::sandbox::{
    close_unexpected_fds, enter_confinement_cpu, fd_is_open, is_char_device, is_unix_socket,
    load_aot_archive, remove_stale_socket,
};
#[cfg(target_os = "freebsd")]
use atrium_gpu_native_executor::sandbox::enter_confinement_gpu;
use atrium_gpu_native_executor::session::{
    serve_rw, serve_unix_stream, SessionContext, SessionOutcome,
};
use atrium_gpu_native_executor::Backend;
use atrium_gpu_native_proto::{
    AotArchive, ShaderTarget, TargetBudget, ATTESTATION_KEY_BYTES,
    ATTESTATION_KEY_GEN_BUDGET_BYTES, ATTESTATION_KEY_GEN_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendKind {
    Gpu,
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Transport {
    Stdin,
    Listen(PathBuf),
}

struct CliConfig {
    backend: BackendKind,
    transport: Transport,
    aot_path: Option<PathBuf>,
    explicit_target: Option<ShaderTarget>,
    cache_dir: Option<PathBuf>,
    jailed_mode: bool,
}

fn usage() {
    eprintln!(
        "Usage: atrium-gpu-native-executor [--backend gpu|cpu] [--transport stdin | --listen <path>] [--aot <path.aota>] [--target gfx1036|gfx12] [--cache-dir <dir>] [--help|-h]"
    );
}

fn parse_args() -> Result<Option<CliConfig>, String> {
    let mut args = env::args();
    let argv0 = args.next().unwrap_or_default();
    let raw_args: Vec<String> = args.collect();

    let mut backend: Option<BackendKind> = None;
    let mut transport_stdin = false;
    let mut listen_path: Option<PathBuf> = None;
    let mut aot_path: Option<PathBuf> = None;
    let mut explicit_target: Option<ShaderTarget> = None;
    let mut cache_dir: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--help" | "-h" => {
                usage();
                return Ok(None);
            }
            "--backend" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--backend requires an argument (gpu|cpu)".to_string())?;
                backend = Some(match val.as_str() {
                    "gpu" => BackendKind::Gpu,
                    "cpu" => BackendKind::Cpu,
                    other => return Err(format!("invalid --backend value: {other}")),
                });
            }
            "--transport" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--transport requires an argument (stdin)".to_string())?;
                if val != "stdin" {
                    return Err(format!("unsupported --transport value: {val} (expected stdin)"));
                }
                transport_stdin = true;
            }
            "--listen" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--listen requires a Unix socket path".to_string())?;
                if val.is_empty() {
                    return Err("--listen path cannot be empty".to_string());
                }
                listen_path = Some(PathBuf::from(val));
            }
            "--aot" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--aot requires a file path".to_string())?;
                if val.is_empty() {
                    return Err("--aot path cannot be empty".to_string());
                }
                aot_path = Some(PathBuf::from(val));
            }
            "--target" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--target requires gfx1036 or gfx12".to_string())?;
                explicit_target = Some(match val.as_str() {
                    "gfx1036" => ShaderTarget::Gfx1036,
                    "gfx12" => ShaderTarget::Gfx12,
                    other => return Err(format!("invalid --target value: {other}")),
                });
            }
            "--cache-dir" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--cache-dir requires a directory path".to_string())?;
                if val.is_empty() {
                    return Err("--cache-dir path cannot be empty".to_string());
                }
                cache_dir = Some(PathBuf::from(val));
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
        i += 1;
    }

    if transport_stdin && listen_path.is_some() {
        return Err("--transport stdin and --listen are mutually exclusive".to_string());
    }

    let argv0_base = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let no_mode_flags = backend.is_none() && !transport_stdin && listen_path.is_none();
    let has_gpu_fd =
        cfg!(target_os = "freebsd") && (is_char_device(3) || env::var_os("ATRIUM_GPU_DEVICE_FD").is_some());
    let jailed_auto =
        argv0_base == "atrium-gpu-native-executor" && no_mode_flags && has_gpu_fd;

    let resolved_backend = match backend {
        Some(b) => b,
        None if jailed_auto => BackendKind::Gpu,
        None => BackendKind::Cpu,
    };
    let transport = match listen_path {
        Some(p) => Transport::Listen(p),
        None => Transport::Stdin,
    };
    let jailed_mode = jailed_auto || (resolved_backend == BackendKind::Gpu && transport == Transport::Stdin);

    Ok(Some(CliConfig {
        backend: resolved_backend,
        transport,
        aot_path,
        explicit_target,
        cache_dir,
        jailed_mode,
    }))
}

#[cfg(target_os = "freebsd")]
fn resolve_gpu_device_fd() -> Result<RawFd, String> {
    let raw = match env::var("ATRIUM_GPU_DEVICE_FD") {
        Ok(val) if !val.is_empty() => val
            .parse::<RawFd>()
            .map_err(|_| format!("invalid ATRIUM_GPU_DEVICE_FD: {val}"))?,
        _ => 3,
    };
    if raw < 3 {
        return Err(format!("GPU device fd {raw} must be >= 3"));
    }
    if !is_char_device(raw) {
        return Err(format!(
            "GPU device fd {raw} is not an open character device"
        ));
    }
    Ok(raw)
}

fn discover_and_load_aot(
    cfg: &CliConfig,
    expected_target: Option<ShaderTarget>,
) -> Result<Option<AotArchive>, String> {
    let explicit_path = cfg.aot_path.clone().or_else(|| {
        env::var_os("ATRIUM_GPU_NATIVE_AOT")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });

    if let Some(path) = explicit_path {
        let archive = load_aot_archive(&path)?;
        if let Some(t) = expected_target {
            if archive.target != t {
                return Err(format!(
                    "AOT archive target {:?} disagrees with expected target {:?}",
                    archive.target, t
                ));
            }
        }
        return Ok(Some(archive));
    }

    // Optional bundle-relative probe in jailed GPU mode.
    if cfg.jailed_mode {
        if let (Some(t), Ok(exe)) = (expected_target, env::current_exe()) {
            if let Some(bin_dir) = exe.parent() {
                let name = match t {
                    ShaderTarget::Gfx1036 => "ludus-gfx1036.aota",
                    ShaderTarget::Gfx12 => "ludus-gfx12.aota",
                };
                let candidate = bin_dir
                    .join("..")
                    .join("share")
                    .join("atrium-gpu-native")
                    .join(name);
                if candidate.is_file() {
                    let archive = load_aot_archive(&candidate)?;
                    if archive.target != t {
                        return Err(format!(
                            "bundle AOT archive {} target {:?} disagrees with expected target {:?}",
                            candidate.display(),
                            archive.target,
                            t
                        ));
                    }
                    return Ok(Some(archive));
                }
            }
        }
    }

    Ok(None)
}

/// Parse and immediately clear `ATRIUM_GPU_NATIVE_CACHE_FD` during single-threaded
/// startup strictly BEFORE `UnixListener::bind` so the parsed fd cannot alias the
/// listener socket. Returns `Some(raw)` only when `--cache-dir` was not passed,
/// `raw >= 3`, `raw != gpu_fd`, and `fd_is_open(raw)`.
fn take_env_cache_fd(cache_dir_set: bool, gpu_fd: Option<RawFd>) -> Option<RawFd> {
    let val = env::var("ATRIUM_GPU_NATIVE_CACHE_FD").ok();
    // SAFETY: Startup is strictly single-threaded before any session or worker
    // threads exist; always clear the env var even if `--cache-dir` was also set.
    unsafe { env::remove_var("ATRIUM_GPU_NATIVE_CACHE_FD") };

    if cache_dir_set {
        return None;
    }
    let raw = val?.trim().parse::<RawFd>().ok()?;
    if raw < 3 || Some(raw) == gpu_fd || !fd_is_open(raw) {
        return None;
    }
    Some(raw)
}

fn adopt_cache(
    cache: &ExecutorShaderCache,
    cfg: &CliConfig,
    gpu_fd: Option<RawFd>,
    env_cache_fd: Option<RawFd>,
    jailed_fd4_open: bool,
) {
    if let Some(ref dir) = cfg.cache_dir {
        if let Some(raw) = ExecutorShaderCache::open_dirfd_path(dir) {
            // SAFETY: `open_dirfd_path` returned a freshly opened `O_CLOEXEC`
            // directory descriptor owned exclusively by this caller.
            let owned = unsafe { OwnedFd::from_raw_fd(raw) };
            let _ = cache.adopt_owned_dirfd(owned);
        }
    } else if let Some(raw) = env_cache_fd {
        // SAFETY: `raw >= 3` was verified open before `UnixListener::bind`,
        // distinct from `gpu_fd` and `listener`, and preserved past
        // `close_unexpected_fds`; taking ownership ensures `FD_CLOEXEC` is set
        // on adoption and `raw` is closed automatically on rejection.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let _ = cache.adopt_owned_dirfd(owned);
    } else if jailed_fd4_open && gpu_fd != Some(4) {
        // SAFETY: fd 4 was verified open and distinct from `gpu_fd`; portcullisd
        // passes the pre-opened executor-only cache dirfd at fd 4.
        let owned = unsafe { OwnedFd::from_raw_fd(4) };
        let _ = cache.adopt_owned_dirfd(owned);
    }
    // Always latch fail-closed mode so no path-based fallback ever runs post-startup.
    cache.disable_path_fallback();
}

fn run_stdin_session<B: Backend>(
    backend: &mut B,
    ctx: &SessionContext<'_>,
) -> SessionOutcome {
    if is_unix_socket(0) {
        // SAFETY: fd 0 was verified via `fstat(0)` to be an open `S_IFSOCK`
        // bidirectional Unix socket passed by portcullisd/parent; we take
        // ownership for this single-session process.
        let stream = unsafe { UnixStream::from_raw_fd(0) };
        serve_unix_stream(stream, backend, ctx)
    } else {
        let mut r = stdin().lock();
        let mut w = stdout().lock();
        serve_rw(&mut r, &mut w, None, backend, ctx)
    }
}

fn is_dir_fd(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` safely returns `-1` (`EBADF`) if `fd` is not open.
    unsafe { libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR }
}

struct LoadedAttestation {
    key: [u8; ATTESTATION_KEY_BYTES],
    key_gen: u64,
    target_budget: Option<TargetBudget>,
}

impl Drop for LoadedAttestation {
    fn drop(&mut self) {
        for b in &mut self.key {
            // SAFETY: volatile zeroization of owned key material prevents dead-store elision.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}

fn is_exact_key_reg_fd(fd: RawFd) -> bool {
    if fd < 0 {
        return false;
    }
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `fstat` safely returns `-1` (`EBADF`) if `fd` is not open.
    unsafe {
        libc::fstat(fd, &mut st) == 0
            && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
            && (st.st_size == ATTESTATION_KEY_BYTES as libc::off_t
                || st.st_size == ATTESTATION_KEY_GEN_BYTES as libc::off_t
                || st.st_size == ATTESTATION_KEY_GEN_BUDGET_BYTES as libc::off_t)
    }
}

fn read_key_and_gen(
    file: &mut File,
    size: libc::off_t,
    label: &str,
) -> Result<LoadedAttestation, String> {
    let (has_gen, has_budget) = if size == ATTESTATION_KEY_BYTES as libc::off_t {
        (false, false)
    } else if size == ATTESTATION_KEY_GEN_BYTES as libc::off_t {
        (true, false)
    } else if size == ATTESTATION_KEY_GEN_BUDGET_BYTES as libc::off_t {
        (true, true)
    } else {
        return Err(format!(
            "{label} has size {size} (expected {ATTESTATION_KEY_BYTES}, {ATTESTATION_KEY_GEN_BYTES}, or {ATTESTATION_KEY_GEN_BUDGET_BYTES})"
        ));
    };
    let mut loaded = LoadedAttestation {
        key: [0u8; ATTESTATION_KEY_BYTES],
        key_gen: 0,
        target_budget: None,
    };
    file.read_exact(&mut loaded.key)
        .map_err(|e| format!("read {label}: {e}"))?;
    if has_gen {
        let mut g = [0u8; 8];
        file.read_exact(&mut g)
            .map_err(|e| format!("read {label} key_gen: {e}"))?;
        loaded.key_gen = u64::from_le_bytes(g);
    }
    if has_budget {
        let mut tail = [0u8; 8];
        file.read_exact(&mut tail)
            .map_err(|e| format!("read {label} target_budget: {e}"))?;
        let budget = TargetBudget::decode_sealed_tail(&tail)
            .map_err(|e| format!("invalid sealed target_budget in {label}: {e}"))?;
        loaded.target_budget = Some(budget);
    }
    let mut extra = [0u8; 1];
    loop {
        match file.read(&mut extra) {
            Ok(0) => break,
            Ok(_) => return Err(format!("{label} has trailing bytes")),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("verify EOF on {label}: {e}")),
        }
    }
    Ok(loaded)
}

fn read_key_from_reg_fd(fd: RawFd) -> Result<LoadedAttestation, String> {
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `st` is a valid output buffer for `fstat`.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(format!(
            "fstat(attest_key_fd={fd}): {}",
            io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!("attestation key fd {fd} is not a regular file/memfd"));
    }
    // SAFETY: `fd >= 3` was dedicated to the attestation key; wrapping in `OwnedFd`
    // ensures it is closed immediately after reading before confinement.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut file = File::from(owned);
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek attestation key fd {fd}: {e}"))?;
    read_key_and_gen(&mut file, st.st_size, &format!("attestation key fd {fd}"))
}

fn read_key_from_file(path: &Path) -> Result<LoadedAttestation, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("open attestation key file {}: {e}", path.display()))?;
    let mut st: libc::stat = {
        // SAFETY: `libc::stat` is POD and overwritten by `fstat`.
        unsafe { std::mem::zeroed() }
    };
    // SAFETY: `file` is an open descriptor and `st` is valid for writes.
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
        return Err(format!(
            "fstat attestation key file {}: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(format!(
            "attestation key file {} is not a regular file",
            path.display()
        ));
    }
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(st.st_mode);
    // SAFETY: `geteuid` has no preconditions or failure modes.
    let euid = unsafe { libc::geteuid() };
    if (mode & 0o077) != 0 || (st.st_uid != euid && st.st_uid != 0) {
        return Err(format!(
            "attestation key file {} has insecure mode/owner (mode={:#o}, uid={})",
            path.display(),
            mode & 0o7777,
            st.st_uid
        ));
    }
    read_key_and_gen(
        &mut file,
        st.st_size,
        &format!("attestation key file {}", path.display()),
    )
}

/// Load the optional per-boot 32-byte, 40-byte generation-tagged, or 48-byte
/// generation+TargetBudget HMAC attestation memfd during single-threaded
/// startup strictly BEFORE `UnixListener::bind`, `close_unexpected_fds`, and
/// Capsicum. Returns `(Option<LoadedAttestation>, env_required)`.
fn load_attestation_key(
    jailed_stdin: bool,
    gpu_fd: Option<RawFd>,
    cache_fd: Option<RawFd>,
    jailed_fd4_dir: bool,
) -> Result<(Option<LoadedAttestation>, bool), String> {
    let env_fd = env::var("ATRIUM_SHADER_ATTEST_KEY_FD").ok();
    let env_file = env::var("ATRIUM_SHADER_ATTEST_KEY_FILE").ok();
    let env_required = env::var("ATRIUM_SHADER_ATTEST_REQUIRED")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    // SAFETY: Startup is strictly single-threaded before any worker threads exist.
    unsafe {
        env::remove_var("ATRIUM_SHADER_ATTEST_KEY_FD");
        env::remove_var("ATRIUM_SHADER_ATTEST_KEY_FILE");
        env::remove_var("ATRIUM_SHADER_ATTEST_REQUIRED");
    }

    let key = if let Some(raw_s) = env_fd.filter(|s| !s.trim().is_empty()) {
        let fd = raw_s
            .trim()
            .parse::<RawFd>()
            .map_err(|_| format!("invalid ATRIUM_SHADER_ATTEST_KEY_FD: {raw_s:?}"))?;
        if fd < 3 || Some(fd) == gpu_fd || Some(fd) == cache_fd {
            return Err(format!("invalid/aliasing ATRIUM_SHADER_ATTEST_KEY_FD: {fd}"));
        }
        Some(read_key_from_reg_fd(fd)?)
    } else if let Some(path_s) = env_file.filter(|s| !s.trim().is_empty()) {
        Some(read_key_from_file(Path::new(&path_s))?)
    } else if jailed_stdin {
        // Broker passes the sealed key memfd at fd 5 (when cache dirfd is
        // at fd 4) or fd 4 (when no cache dirfd was passed).
        let cand: RawFd = if jailed_fd4_dir { 5 } else { 4 };
        if Some(cand) != gpu_fd && Some(cand) != cache_fd && is_exact_key_reg_fd(cand) {
            Some(read_key_from_reg_fd(cand)?)
        } else {
            None
        }
    } else {
        None
    };

    Ok((key, env_required))
}

fn run() -> Result<(), String> {
    let Some(cfg) = parse_args()? else {
        return Ok(());
    };

    match cfg.backend {
        BackendKind::Gpu => {
            #[cfg(not(target_os = "freebsd"))]
            {
                let _ = cfg;
                Err("--backend gpu is only supported on FreeBSD (Atrium 'A' GPU ABI)".to_string())
            }
            #[cfg(target_os = "freebsd")]
            {
                let gpu_raw_fd = resolve_gpu_device_fd()?;
                let env_cache_fd = take_env_cache_fd(cfg.cache_dir.is_some(), Some(gpu_raw_fd));
                let jailed_fd4 = cfg.transport == Transport::Stdin
                    && cfg.cache_dir.is_none()
                    && env_cache_fd.is_none()
                    && gpu_raw_fd != 4
                    && is_dir_fd(4);
                let (attest_key, _env_required) = load_attestation_key(
                    cfg.transport == Transport::Stdin,
                    Some(gpu_raw_fd),
                    env_cache_fd,
                    jailed_fd4,
                )?;

                let listener = match &cfg.transport {
                    Transport::Listen(path) => {
                        remove_stale_socket(path)
                            .map_err(|e| format!("remove_stale_socket({}): {e}", path.display()))?;
                        let l = UnixListener::bind(path)
                            .map_err(|e| format!("UnixListener::bind({}): {e}", path.display()))?;
                        Some(l)
                    }
                    Transport::Stdin => None,
                };

                // Close unexpected inherited fds before initializing GPU/cache objects.
                let mut keep = vec![gpu_raw_fd];
                if let Some(cfd) = env_cache_fd {
                    keep.push(cfd);
                }
                if jailed_fd4 {
                    keep.push(4);
                }
                if let Some(ref l) = listener {
                    keep.push(l.as_raw_fd());
                }
                close_unexpected_fds(&keep);

                // SAFETY: `gpu_raw_fd >= 3` was verified to be an open character
                // device passed exclusively to this executor.
                let owned_gpu = unsafe { OwnedFd::from_raw_fd(gpu_raw_fd) };
                let mut backend = GpuBackend::from_owned_fd(owned_gpu, cfg.explicit_target)
                    .map_err(|e| format!("GPU backend init failed: {e}"))?;
                if let Some(budget) = attest_key.as_ref().and_then(|a| a.target_budget) {
                    backend.set_target_budget(budget);
                }
                let target = backend.shader_target();

                let aot = discover_and_load_aot(&cfg, Some(target))?;
                if let Some(ref archive) = aot {
                    backend
                        .load_visbuf_aot(archive)
                        .map_err(|e| format!("VisBuf AOT shader upload failed: {e}"))?;
                }
                let cache = ExecutorShaderCache::new();
                adopt_cache(&cache, &cfg, Some(gpu_raw_fd), env_cache_fd, jailed_fd4);

                // Enter irreversible FreeBSD Capsicum confinement on the GPU device fd.
                enter_confinement_gpu(backend.device_fd())?;

                // Production hardware backend always fails closed on unauthenticated
                // `ShaderRef::Compiled` (SystemAot continues working from the verified AOT archive).
                let ctx = SessionContext {
                    aot: aot.as_ref(),
                    cache: &cache,
                    log_cache_stats: true,
                    attestation_key: attest_key.as_ref().map(|a| &a.key),
                    attestation_key_gen: attest_key.as_ref().map_or(0, |a| a.key_gen),
                    require_attestation: true,
                };

                match listener {
                    None => match run_stdin_session(&mut backend, &ctx) {
                        SessionOutcome::CleanExit => Ok(()),
                        SessionOutcome::Poisoned(reason) => Err(reason),
                    },
                    Some(l) => {
                        for incoming in l.incoming() {
                            match incoming {
                                Ok(stream) => {
                                    backend.reset_session();
                                    let _ = serve_unix_stream(stream, &mut backend, &ctx);
                                }
                                Err(e) => return Err(format!("accept failed: {e}")),
                            }
                        }
                        Ok(())
                    }
                }
            }
        }
        BackendKind::Cpu => {
            let env_cache_fd = take_env_cache_fd(cfg.cache_dir.is_some(), None);
            let jailed_fd4 = cfg.transport == Transport::Stdin
                && cfg.cache_dir.is_none()
                && env_cache_fd.is_none()
                && is_dir_fd(4);
            let (attest_key, env_required) = load_attestation_key(
                cfg.transport == Transport::Stdin,
                None,
                env_cache_fd,
                jailed_fd4,
            )?;

            let aot = discover_and_load_aot(&cfg, cfg.explicit_target)?;
            let target = match (cfg.explicit_target, aot.as_ref()) {
                (Some(t), _) => t,
                (None, Some(a)) => a.target,
                (None, None) => ShaderTarget::Gfx1036,
            };

            let listener = match &cfg.transport {
                Transport::Listen(path) => {
                    remove_stale_socket(path)
                        .map_err(|e| format!("remove_stale_socket({}): {e}", path.display()))?;
                    let l = UnixListener::bind(path)
                        .map_err(|e| format!("UnixListener::bind({}): {e}", path.display()))?;
                    Some(l)
                }
                Transport::Stdin => None,
            };

            let mut keep = Vec::new();
            if let Some(cfd) = env_cache_fd {
                keep.push(cfd);
            }
            if jailed_fd4 {
                keep.push(4);
            }
            if let Some(ref l) = listener {
                keep.push(l.as_raw_fd());
            }
            close_unexpected_fds(&keep);

            let cache = ExecutorShaderCache::new();
            adopt_cache(&cache, &cfg, None, env_cache_fd, jailed_fd4);

            // Enter Capsicum confinement unconditionally on FreeBSD (including
            // `--backend cpu --listen`, since `accept(2)` on an already-bound
            // listener fd is permitted in capability mode).
            enter_confinement_cpu()?;

            let sealed_budget = attest_key.as_ref().and_then(|a| a.target_budget);
            let ctx = SessionContext {
                aot: aot.as_ref(),
                cache: &cache,
                log_cache_stats: true,
                attestation_key: attest_key.as_ref().map(|a| &a.key),
                attestation_key_gen: attest_key.as_ref().map_or(0, |a| a.key_gen),
                require_attestation: env_required || attest_key.is_some(),
            };

            match listener {
                None => {
                    let mut backend = CpuBackend::new(target);
                    if let Some(budget) = sealed_budget {
                        backend.set_target_budget(budget);
                    }
                    match run_stdin_session(&mut backend, &ctx) {
                        SessionOutcome::CleanExit => Ok(()),
                        SessionOutcome::Poisoned(reason) => Err(reason),
                    }
                }
                Some(l) => {
                    for incoming in l.incoming() {
                        match incoming {
                            Ok(stream) => {
                                // Every accepted connection gets a completely fresh isolated session.
                                let mut backend = CpuBackend::new(target);
                                if let Some(budget) = sealed_budget {
                                    backend.set_target_budget(budget);
                                }
                                let _ = serve_unix_stream(stream, &mut backend, &ctx);
                            }
                            Err(e) => return Err(format!("accept failed: {e}")),
                        }
                    }
                    Ok(())
                }
            }
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("atrium-gpu-native-executor: {msg}");
            ExitCode::FAILURE
        }
    }
}
