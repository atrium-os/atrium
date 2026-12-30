//! §7.5 `[[workers]]` two-process hardening: trusted `peregrinus-bridge` parent
//! and zero-capability `vaahana-worker` child over a `socketpair` (`PGW1` init + `FEN1` wire).

use std::ffi::CString;
use std::fs::File;
#[cfg(feature = "vaahana-engine")]
use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(feature = "vaahana-engine")]
use std::os::unix::fs::PermissionsExt;
#[cfg(feature = "vaahana-engine")]
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
#[cfg(any(feature = "vaahana-engine", test))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
#[cfg(feature = "vaahana-engine")]
use std::thread;
use std::time::Duration;

use atrium_worker::Workers;
#[cfg(feature = "mock-guest")]
use peregrinus_bridge::{BridgeError, CliGuestBackend};
use peregrinus_bridge::{ForumMenuClient, FrescoBridgeConfig, TabulaClient};
use peregrinus_manifest::{AppearancePolicy, IsolationMode, Mode, PeregrinusManifest, Target};
use serde::{Deserialize, Serialize};

use crate::bridge_server;
#[cfg(feature = "vaahana-engine")]
use crate::bridge_server::accept_until_stop;
#[cfg(feature = "vaahana-engine")]
use crate::rootfs::{create_private_short_dir, resolve_overlay_base};

/// Magic prefix for the parent -> worker initialization frame.
pub const WORKER_INIT_MAGIC: [u8; 4] = *b"PGW1";
/// Supported `PGW1` protocol version.
pub const WORKER_INIT_VERSION: u32 = 1;
/// Maximum serialized JSON payload bytes in a `PGW1` frame (64 KiB).
pub const MAX_WORKER_INIT_BYTES: usize = 64 * 1024;
/// Maximum number of arguments carried in `WorkerInit`.
pub const MAX_WORKER_INIT_ARGS: usize = 4096;
/// Maximum byte length of a single argument carried in `WorkerInit`.
pub const MAX_WORKER_INIT_ARG_BYTES: usize = 32 * 1024;

const WORKER_NAME: &str = "vaahana-worker";
const WORKER_CLI_DONE_MAGIC: [u8; 4] = *b"PGD1";
const WORKER_INIT_HEADER_LEN: usize = 12;
const WORKER_CLI_STATUS_LEN: usize = 8;
#[cfg(feature = "vaahana-engine")]
const MAX_UNIX_SOCK_PATH_BYTES: usize = 100;
#[cfg(any(feature = "vaahana-engine", test))]
const RELAY_BUF_CAP: usize = 256 * 1024;
#[cfg(any(feature = "vaahana-engine", test))]
const RELAY_POLL_MS: i32 = 10;

/// Selected execution backend sent from bridge parent to worker child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerEngineMode {
    Mock,
    Engine,
}

/// Initialization payload transferred once from parent to worker over `socketpair`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInit {
    pub engine: WorkerEngineMode,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
}

impl WorkerInit {
    /// Validate all fields fail-closed against theme allowlist and argument bounds.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(ref raw_theme) = self.theme {
            if crate::validate_theme_name(raw_theme).is_none() {
                return Err(format!("invalid PGW1 theme {raw_theme:?}"));
            }
        }
        if self.args.len() > MAX_WORKER_INIT_ARGS {
            return Err(format!(
                "PGW1 args length {} exceeds {MAX_WORKER_INIT_ARGS}",
                self.args.len()
            ));
        }
        for arg in &self.args {
            if arg.len() > MAX_WORKER_INIT_ARG_BYTES {
                return Err(format!(
                    "PGW1 arg length {} exceeds {MAX_WORKER_INIT_ARG_BYTES}",
                    arg.len()
                ));
            }
            if arg.contains('\0') {
                return Err("NUL byte in PGW1 arg".into());
            }
        }
        Ok(())
    }
}

/// Encode and validate a `PGW1` initialization frame into a bounded byte vector.
pub fn encode_worker_init(init: &WorkerInit) -> Result<Vec<u8>, String> {
    init.validate()?;
    let payload =
        serde_json::to_vec(init).map_err(|e| format!("serialize PGW1 WorkerInit: {e}"))?;
    if payload.is_empty() || payload.len() > MAX_WORKER_INIT_BYTES {
        return Err(format!(
            "PGW1 payload length {} out of bounds (1..={MAX_WORKER_INIT_BYTES})",
            payload.len()
        ));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| "PGW1 payload length overflows u32".to_string())?;
    let mut out = Vec::with_capacity(WORKER_INIT_HEADER_LEN + payload.len());
    out.extend_from_slice(&WORKER_INIT_MAGIC);
    out.extend_from_slice(&WORKER_INIT_VERSION.to_le_bytes());
    out.extend_from_slice(&len_u32.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Write a validated `PGW1` initialization frame to `w`.
pub fn write_worker_init(w: &mut impl Write, init: &WorkerInit) -> Result<(), String> {
    let frame = encode_worker_init(init)?;
    w.write_all(&frame)
        .map_err(|e| format!("write PGW1 frame: {e}"))?;
    w.flush().map_err(|e| format!("flush PGW1 frame: {e}"))?;
    Ok(())
}

/// Read and strictly validate a `PGW1` initialization frame from `r`.
pub fn read_worker_init(r: &mut impl Read) -> Result<WorkerInit, String> {
    let mut hdr = [0u8; WORKER_INIT_HEADER_LEN];
    r.read_exact(&mut hdr)
        .map_err(|e| format!("read PGW1 header: {e}"))?;
    if hdr[0..4] != WORKER_INIT_MAGIC {
        return Err("invalid PGW1 magic".into());
    }
    let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    if version != WORKER_INIT_VERSION {
        return Err(format!("unsupported PGW1 version {version}"));
    }
    let len_u32 = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let len = usize::try_from(len_u32)
        .map_err(|_| "PGW1 payload length overflows usize".to_string())?;
    if len == 0 || len > MAX_WORKER_INIT_BYTES {
        return Err(format!(
            "PGW1 payload length {len} exceeds bounds (1..={MAX_WORKER_INIT_BYTES})"
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)
        .map_err(|e| format!("read PGW1 payload: {e}"))?;
    let init: WorkerInit =
        serde_json::from_slice(&payload).map_err(|e| format!("parse PGW1 JSON: {e}"))?;
    init.validate()?;
    Ok(init)
}

fn write_cli_exit_status(w: &mut impl Write, code: i32) -> Result<(), String> {
    let mut buf = [0u8; WORKER_CLI_STATUS_LEN];
    buf[0..4].copy_from_slice(&WORKER_CLI_DONE_MAGIC);
    buf[4..8].copy_from_slice(&code.to_le_bytes());
    w.write_all(&buf)
        .map_err(|e| format!("write worker CLI exit status: {e}"))?;
    w.flush()
        .map_err(|e| format!("flush worker CLI exit status: {e}"))?;
    Ok(())
}

fn read_cli_exit_status(r: &mut impl Read) -> Result<i32, String> {
    let mut buf = [0u8; WORKER_CLI_STATUS_LEN];
    r.read_exact(&mut buf)
        .map_err(|e| format!("read worker CLI exit status: {e}"))?;
    if buf[0..4] != WORKER_CLI_DONE_MAGIC {
        return Err("invalid worker CLI exit status magic".into());
    }
    Ok(i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]))
}

fn select_engine_mode() -> Result<WorkerEngineMode, String> {
    match std::env::var("PEREGRINUS_ENGINE").ok().as_deref() {
        Some("mock") => Ok(WorkerEngineMode::Mock),
        Some("vaahana") => {
            if cfg!(feature = "vaahana-engine") {
                Ok(WorkerEngineMode::Engine)
            } else {
                Err("PEREGRINUS_ENGINE=vaahana requested, but vaahana-engine feature is disabled".into())
            }
        }
        Some(other) => Err(format!("invalid PEREGRINUS_ENGINE value {other:?}")),
        None => {
            if cfg!(feature = "vaahana-engine") {
                Ok(WorkerEngineMode::Engine)
            } else {
                Ok(WorkerEngineMode::Mock)
            }
        }
    }
}

fn build_worker_init(extra_args: &[String], theme: Option<String>) -> Result<WorkerInit, String> {
    let init = WorkerInit {
        engine: select_engine_mode()?,
        theme,
        args: extra_args.to_vec(),
    };
    init.validate()?;
    Ok(init)
}

fn load_workers(bundle_root: &Path) -> Result<Workers, String> {
    let local = std::env::var("ATRIUM_WORKERS").is_ok_and(|v| v == "local");
    Workers::from_root(bundle_root, local).map_err(|e| format!("load atrium.toml workers: {e}"))
}

/// Parent-side entry point for `isolation = "worker"` bundles (`bin/launch`).
pub fn run_worker_bridge_parent(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    extra_args: &[String],
) -> Result<i32, String> {
    manifest
        .validate()
        .map_err(|e| format!("invalid peregrinus.toml: {e}"))?;
    let workers = load_workers(bundle_root)?;

    match manifest.mode {
        Mode::Cli => {
            let theme = if manifest.appearance == AppearancePolicy::LightOnly {
                Some("atrium-light".to_owned())
            } else {
                crate::theme_from_env().map(str::to_owned)
            };
            let init = build_worker_init(extra_args, theme)?;
            run_worker_bridge_parent_cli(&workers, &init)
        }
        Mode::Gui => {
            let mut fresco = fresco_client::Connection::connect_default()
                .map_err(|e| format!("connect frescod: {e}"))?;
            let theme = crate::resolve_theme(
                manifest.appearance,
                crate::theme_from_env(),
                Some(&mut fresco),
            );
            let init = build_worker_init(extra_args, Some(theme.to_owned()))?;
            let tabula = peregrinus_bridge::TabulaClient::connect(
                &peregrinus_bridge::default_tabula_socket(),
            )
            .ok();
            let forum_menu = ForumMenuClient::try_connect_default();
            run_worker_bridge_parent_gui_with_clients(
                manifest,
                &workers,
                &init,
                fresco,
                tabula,
                forum_menu,
            )
        }
    }
}

fn run_worker_bridge_parent_cli(workers: &Workers, init: &WorkerInit) -> Result<i32, String> {
    let stdout = io::stdout();
    let mut worker = workers
        .spawn_socket(WORKER_NAME, &[stdout.as_fd()])
        .map_err(|e| format!("spawn {WORKER_NAME}: {e}"))?;
    worker
        .sock
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set write timeout on worker socket: {e}"))?;
    if let Err(e) = write_worker_init(&mut worker.sock, init) {
        worker.kill();
        return Err(e);
    }
    let _ = worker.sock.shutdown(Shutdown::Write);

    let status_res = read_cli_exit_status(&mut worker.sock);
    match (status_res, worker.wait()) {
        (Ok(guest_code), Some(_)) => Ok(guest_code),
        (Ok(_), None) => Err(format!("{WORKER_NAME} was killed by signal or resource limit")),
        (Err(e), Some(exit_code)) if exit_code != 0 => Err(format!(
            "{WORKER_NAME} exited with status {exit_code} before reporting CLI status ({e})"
        )),
        (Err(e), _) => Err(format!("{WORKER_NAME} failed before reporting CLI status: {e}")),
    }
}

/// Run the GUI worker bridge parent against a caller-supplied `fresco_client::Connection`
/// (public for integration tests using a mock `frescod` socketpair).
pub fn run_worker_bridge_parent_gui_with_fresco(
    manifest: &PeregrinusManifest,
    workers: &Workers,
    init: &WorkerInit,
    fresco: fresco_client::Connection,
    tabula: Option<TabulaClient>,
) -> Result<i32, String> {
    run_worker_bridge_parent_gui_with_clients(manifest, workers, init, fresco, tabula, None)
}

/// Run the GUI worker bridge parent with caller-supplied `fresco_client::Connection`,
/// optional `TabulaClient`, and optional `ForumMenuClient`.
pub fn run_worker_bridge_parent_gui_with_clients(
    manifest: &PeregrinusManifest,
    workers: &Workers,
    init: &WorkerInit,
    mut fresco: fresco_client::Connection,
    tabula: Option<TabulaClient>,
    forum_menu: Option<ForumMenuClient>,
) -> Result<i32, String> {
    init.validate()?;
    let effective_theme = crate::resolve_theme(
        manifest.appearance,
        init.theme.as_deref(),
        Some(&mut fresco),
    );
    let mut effective_init = init.clone();
    effective_init.theme = Some(effective_theme.to_owned());

    let mut worker = workers
        .spawn_socket(WORKER_NAME, &[])
        .map_err(|e| format!("spawn {WORKER_NAME}: {e}"))?;
    worker
        .sock
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set write timeout on worker socket: {e}"))?;
    if let Err(e) = write_worker_init(&mut worker.sock, &effective_init) {
        worker.kill();
        return Err(e);
    }

    let sock_for_bridge = worker
        .sock
        .try_clone()
        .map_err(|e| format!("clone worker socket for FEN1 bridge: {e}"))?;
    let config = FrescoBridgeConfig {
        title: manifest.entrypoint.clone(),
        client_decorations: manifest.display.client_decorations,
        hidpi_aware: manifest.display.hidpi_aware,
        translate_hid_to_evdev: manifest.target == Target::WindowsX86_64,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let serve_res = bridge_server::serve_stream_with_options(
        sock_for_bridge,
        fresco,
        config,
        bridge_server::BridgeServerOptions {
            tabula,
            forum_menu,
            force_light_only: manifest.appearance == AppearancePolicy::LightOnly,
            push_initial_appearance: effective_init.engine == WorkerEngineMode::Engine,
        },
        &stop,
    );
    if let Err(e) = serve_res {
        worker.kill();
        return Err(format!("FEN1 worker bridge error: {e}"));
    }

    match worker.wait() {
        Some(code) => Ok(code),
        None => Err(format!("{WORKER_NAME} crashed or was killed")),
    }
}

fn resolve_worker_manifest_path(toml_path: &Path) -> PathBuf {
    if toml_path == Path::new("/peregrinus.toml") && !toml_path.exists() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(bin_dir) = exe.parent() {
                if bin_dir.file_name().is_some_and(|n| n == "bin") {
                    if let Some(bundle_root) = bin_dir.parent() {
                        let candidate = bundle_root.join("peregrinus.toml");
                        if candidate.is_file() {
                            return candidate;
                        }
                    }
                }
            }
        }
    }
    toml_path.to_path_buf()
}

fn claim_parent_socket_and_redirect_stdin(expect_cli_stdout: bool) -> Result<UnixStream, String> {
    // When parent passed stdout on fd 3 for Mode::Cli, claim it and dup2 onto STDOUT_FILENO;
    // still tolerate direct Mode::Cli worker launches with 0 extra descriptors.
    // SAFETY: `fcntl(F_GETFD)` queries descriptor 3 without side effects.
    let extra = if expect_cli_stdout && unsafe { libc::fcntl(3, libc::F_GETFD) } >= 0 {
        1
    } else {
        0
    };
    let st = atrium_worker::socket_worker_jail_only(extra)
        .map_err(|e| format!("claim worker socket on fd 0: {e}"))?;
    if let Some(out_fd) = st.extra.first() {
        // SAFETY: `out_fd` is an open stdout descriptor given by the parent; `dup2`
        // atomically maps it to STDOUT_FILENO before `st.extra` closes fd 3 on drop.
        if unsafe { libc::dup2(out_fd.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
            return Err(format!(
                "redirect fd 1 to parent stdout: {}",
                io::Error::last_os_error()
            ));
        }
    }
    drop(st.extra);
    let raw0 = st.sock.as_raw_fd();
    // Duplicate to fd >= 3 with FD_CLOEXEC before replacing fd 0 with `/dev/null` so guest
    // reads from stdin never touch `parent_sock`.
    // SAFETY: `raw0` is an open socket fd owned by `st.sock`.
    let dup_fd = unsafe { libc::fcntl(raw0, libc::F_DUPFD_CLOEXEC, 3) };
    if dup_fd < 0 {
        return Err(format!(
            "duplicate worker socket fd 0: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `dup_fd` is a newly duplicated open socket fd owned solely here.
    let parent_sock = unsafe { UnixStream::from_raw_fd(dup_fd) };

    let devnull = File::open("/dev/null")
        .map_err(|e| format!("open /dev/null for stdin redirect: {e}"))?;
    // SAFETY: `devnull` is a valid open fd and `STDIN_FILENO` is fd 0; `dup2` atomically
    // closes the old fd 0 socket reference while `parent_sock` retains the duplicated fd.
    if unsafe { libc::dup2(devnull.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(format!(
            "redirect fd 0 to /dev/null: {}",
            io::Error::last_os_error()
        ));
    }
    drop(devnull);
    // Prevent `st.sock` Drop from closing fd 0 (which now points to `/dev/null`).
    std::mem::forget(st.sock);
    Ok(parent_sock)
}

fn enter_worker_capability_mode() -> Result<(), String> {
    #[cfg(target_os = "freebsd")]
    {
        atrium_worker::enter_capability_mode()
            .map_err(|e| format!("enter capability mode: {e}"))?;
    }
    Ok(())
}

#[cfg(feature = "mock-guest")]
fn dir_open_flags() -> libc::c_int {
    #[cfg(target_os = "freebsd")]
    {
        // On FreeBSD Capsicum, O_PATH requires only CAP_LOOKUP (not CAP_READ).
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }
}

#[cfg(feature = "mock-guest")]
fn open_confined_bundle_root(bundle_root: &Path) -> Result<OwnedFd, String> {
    use std::os::unix::ffi::OsStrExt;
    let c_root = CString::new(bundle_root.as_os_str().as_bytes())
        .map_err(|_| "NUL byte in bundle_root path".to_owned())?;
    let flags = dir_open_flags();
    // SAFETY: `c_root` is a valid NUL-terminated path.
    let fd = unsafe { libc::open(c_root.as_ptr(), flags) };
    if fd < 0 {
        return Err(format!(
            "open bundle_root {} for confined CLI mock: {}",
            bundle_root.display(),
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `fd` was just returned open and non-negative from `open`.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    #[cfg(target_os = "freebsd")]
    {
        use libc::{
            cap_rights_limit, cap_rights_t, __cap_rights_init, CAP_CREATE, CAP_FSTAT,
            CAP_FTRUNCATE, CAP_LOOKUP, CAP_MKDIRAT, CAP_RIGHTS_VERSION, CAP_WRITE,
        };
        // SAFETY: `r` is stack-owned, zeroed, initialized with a 0-terminated variadic list,
        // and applied to `owned` before entering capability mode.
        unsafe {
            let mut r: cap_rights_t = std::mem::zeroed();
            __cap_rights_init(
                CAP_RIGHTS_VERSION,
                &mut r,
                CAP_LOOKUP,
                CAP_CREATE,
                CAP_WRITE,
                CAP_MKDIRAT,
                CAP_FSTAT,
                CAP_FTRUNCATE,
                0u64,
            );
            if cap_rights_limit(owned.as_raw_fd(), &r) != 0 {
                return Err(format!(
                    "cap_rights_limit(bundle_root): {}",
                    io::Error::last_os_error()
                ));
            }
        }
    }

    Ok(owned)
}

#[cfg(feature = "mock-guest")]
struct ConfinedMockCliBackend {
    root_dir: Option<OwnedFd>,
}

#[cfg(feature = "mock-guest")]
impl ConfinedMockCliBackend {
    fn write_relative(&self, rel: &str, contents: &[u8]) -> Result<(), BridgeError> {
        let root_dir = self
            .root_dir
            .as_ref()
            .ok_or(BridgeError::Invalid("bundle_root descriptor not opened"))?;
        let mut comps = rel.split('/').peekable();
        let mut cur_fd: Option<OwnedFd> = None;
        while let Some(seg) = comps.next() {
            let c_seg = CString::new(seg)
                .map_err(|_| BridgeError::Invalid("NUL byte in --write segment"))?;
            let dirfd: RawFd = cur_fd
                .as_ref()
                .map_or(root_dir.as_raw_fd(), |f| f.as_raw_fd());
            if comps.peek().is_some() {
                // SAFETY: `dirfd` is an open directory fd and `c_seg` is NUL-terminated.
                let mk = unsafe { libc::mkdirat(dirfd, c_seg.as_ptr(), 0o755) };
                if mk < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::AlreadyExists {
                        return Err(BridgeError::Io(err));
                    }
                }
                let flags = dir_open_flags();
                // SAFETY: `dirfd` is an open directory fd and `c_seg` is NUL-terminated.
                let next = unsafe { libc::openat(dirfd, c_seg.as_ptr(), flags) };
                if next < 0 {
                    return Err(BridgeError::Io(io::Error::last_os_error()));
                }
                // SAFETY: `next` was just returned open and non-negative from `openat`.
                cur_fd = Some(unsafe { OwnedFd::from_raw_fd(next) });
            } else {
                let flags = libc::O_WRONLY
                    | libc::O_CREAT
                    | libc::O_TRUNC
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC;
                // SAFETY: `dirfd` is an open directory fd and `c_seg` is NUL-terminated.
                let out_fd = unsafe { libc::openat(dirfd, c_seg.as_ptr(), flags, 0o644) };
                if out_fd < 0 {
                    return Err(BridgeError::Io(io::Error::last_os_error()));
                }
                // SAFETY: `out_fd` was just returned open and non-negative from `openat`.
                let mut f = unsafe { File::from_raw_fd(out_fd) };
                f.write_all(contents)?;
                f.flush()?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "mock-guest")]
impl CliGuestBackend for ConfinedMockCliBackend {
    fn execute_cli(
        &mut self,
        manifest: &PeregrinusManifest,
        _bundle_root: &Path,
        args: &[String],
        stdout: &mut dyn Write,
        _stderr: &mut dyn Write,
    ) -> Result<i32, BridgeError> {
        let mut exit_code = 0i32;
        let mut write_rel: Option<String> = None;
        let mut message = format!("peregrinus-mock-guest cli: entrypoint={}", manifest.entrypoint);

        for arg in args {
            if let Some(code_str) = arg.strip_prefix("--exit=") {
                exit_code = code_str
                    .parse::<i32>()
                    .map_err(|_| BridgeError::Invalid("invalid --exit code"))?;
            } else if let Some(rel) = arg.strip_prefix("--write=") {
                peregrinus_manifest::validate_rel_path("cli --write", rel)
                    .map_err(|_| BridgeError::Invalid("invalid relative path in --write"))?;
                write_rel = Some(rel.to_owned());
            } else if let Some(msg) = arg.strip_prefix("--print=") {
                message = msg.to_owned();
            }
        }

        writeln!(stdout, "{message}")?;
        stdout.flush()?;

        if let Some(rel) = write_rel {
            self.write_relative(&rel, format!("{message}\n").as_bytes())?;
        }
        Ok(exit_code)
    }
}

/// Safe Rust entry point underlying [`crate::peregrinus_run_worker`].
pub fn run_worker_entry(toml_path: &Path) -> Result<i32, String> {
    let resolved_toml = resolve_worker_manifest_path(toml_path);
    let text = crate::read_bounded_manifest(&resolved_toml)?;
    let manifest =
        PeregrinusManifest::parse(&text).map_err(|e| format!("parse peregrinus.toml: {e}"))?;
    if manifest.isolation != IsolationMode::Worker {
        return Err("peregrinus.toml does not enable isolation = \"worker\"".into());
    }
    let bundle_root = resolved_toml
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));

    let mut parent_sock = claim_parent_socket_and_redirect_stdin(manifest.mode == Mode::Cli)?;
    parent_sock
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set PGW1 read timeout: {e}"))?;
    let init = read_worker_init(&mut parent_sock)?;
    parent_sock
        .set_read_timeout(None)
        .map_err(|e| format!("clear read timeout after PGW1: {e}"))?;

    match (init.engine, manifest.mode) {
        (WorkerEngineMode::Mock, Mode::Gui) => {
            #[cfg(feature = "mock-guest")]
            {
                enter_worker_capability_mode()?;
                let w = manifest.display.logical_width.min(640);
                let h = manifest.display.logical_height.min(480);
                let report = peregrinus_bridge::run_mock_guest_on_stream(
                    parent_sock,
                    peregrinus_bridge::MockGuestScenario::RgbaAndDamage {
                        width: w,
                        height: h,
                    },
                    None,
                )
                .map_err(|e| format!("mock gui worker: {e}"))?;
                if report.acks_received < 2 {
                    return Err(format!(
                        "expected >= 2 FEN1 ACKs, got {}",
                        report.acks_received
                    ));
                }
                Ok(0)
            }
            #[cfg(not(feature = "mock-guest"))]
            {
                let _ = parent_sock;
                Err("mock-guest feature is disabled".into())
            }
        }
        (WorkerEngineMode::Mock, Mode::Cli) => {
            #[cfg(feature = "mock-guest")]
            {
                let needs_write = manifest
                    .args
                    .iter()
                    .chain(init.args.iter())
                    .any(|a| a.starts_with("--write="));
                let mut backend = ConfinedMockCliBackend {
                    root_dir: if needs_write {
                        Some(open_confined_bundle_root(bundle_root)?)
                    } else {
                        None
                    },
                };
                enter_worker_capability_mode()?;
                let mut stdout = io::stdout();
                let mut stderr = io::stderr();
                let code = peregrinus_bridge::run_cli_bundle(
                    &manifest,
                    bundle_root,
                    &init.args,
                    &mut backend,
                    &mut stdout,
                    &mut stderr,
                )
                .map_err(|e| e.to_string())?;
                write_cli_exit_status(&mut parent_sock, code)?;
                Ok(code)
            }
            #[cfg(not(feature = "mock-guest"))]
            {
                let _ = (bundle_root, parent_sock);
                Err("mock-guest feature is disabled".into())
            }
        }
        (WorkerEngineMode::Engine, Mode::Cli) => {
            #[cfg(feature = "vaahana-engine")]
            {
                let code = crate::run_vaahana_engine_cli(
                    &manifest,
                    bundle_root,
                    &init.args,
                    init.theme.as_deref(),
                )?;
                write_cli_exit_status(&mut parent_sock, code)?;
                Ok(code)
            }
            #[cfg(not(feature = "vaahana-engine"))]
            {
                let _ = (bundle_root, parent_sock);
                Err("vaahana-engine feature is disabled".into())
            }
        }
        (WorkerEngineMode::Engine, Mode::Gui) => {
            #[cfg(feature = "vaahana-engine")]
            {
                run_worker_vaahana_gui(&manifest, bundle_root, &init, parent_sock)
            }
            #[cfg(not(feature = "vaahana-engine"))]
            {
                let _ = (bundle_root, parent_sock);
                Err("vaahana-engine feature is disabled".into())
            }
        }
    }
}

#[cfg(feature = "vaahana-engine")]
fn run_worker_vaahana_gui(
    manifest: &PeregrinusManifest,
    bundle_root: &Path,
    init: &WorkerInit,
    parent_sock: UnixStream,
) -> Result<i32, String> {
    let overlay_base =
        resolve_overlay_base(None, Some(bundle_root)).map_err(|e| e.to_string())?;
    let (_rootfs_guard, entry, combined_args) =
        crate::prepare_vaahana_execution(manifest, bundle_root, &overlay_base, &init.args)?;

    let sock_dir = create_private_short_dir(&overlay_base, "pg")
        .map_err(|e| format!("create private worker socket dir: {e}"))?;
    let sock_path = sock_dir.path().join("f.sock");
    if sock_path.as_os_str().len() >= MAX_UNIX_SOCK_PATH_BYTES {
        return Err(format!(
            "worker socket path {} exceeds AF_UNIX sun_path limit ({MAX_UNIX_SOCK_PATH_BYTES} bytes)",
            sock_path.display()
        ));
    }

    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("bind worker FEN1 socket {}: {e}", sock_path.display()))?;
    fs::set_permissions(&sock_path, Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod worker FEN1 socket {}: {e}", sock_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on worker FEN1 listener: {e}"))?;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let relay_stop = Arc::clone(&stop_flag);
    let relay_handle = thread::Builder::new()
        .name("peregrinus-worker-relay".into())
        .spawn(move || relay_listener_to_parent(listener, parent_sock, relay_stop))
        .map_err(|e| format!("spawn worker FEN1 relay thread: {e}"))?;

    let env =
        crate::build_vaahana_env_with_theme(manifest.target, Some(&sock_path), init.theme.as_deref());
    let run_res = crate::run_vaahana_target(manifest.target, &entry, &combined_args, &env);

    stop_flag.store(true, Ordering::Release);
    let relay_res = relay_handle
        .join()
        .map_err(|_| "worker FEN1 relay thread panicked".to_string())?;

    match (run_res, relay_res) {
        (Ok(code), Ok(())) => Ok(code),
        (Err(e), _) => Err(e),
        (Ok(_), Err(e)) => Err(format!("worker FEN1 relay error: {e}")),
    }
}

#[cfg(feature = "vaahana-engine")]
fn relay_listener_to_parent(
    listener: UnixListener,
    mut parent_sock: UnixStream,
    stop_flag: Arc<AtomicBool>,
) -> Result<(), String> {
    let Some(mut guest_conn) = accept_until_stop(&listener, &stop_flag)? else {
        let _ = parent_sock.shutdown(Shutdown::Both);
        return Ok(());
    };
    relay_bidirectional(&mut guest_conn, &mut parent_sock, &stop_flag)
}

#[cfg(any(feature = "vaahana-engine", test))]
fn pump_read(src: &mut UnixStream, dst: &mut Vec<u8>, eof: &mut bool) -> io::Result<()> {
    let mut chunk = [0u8; 16 * 1024];
    while dst.len() < RELAY_BUF_CAP {
        let room = RELAY_BUF_CAP - dst.len();
        let max_read = room.min(chunk.len());
        let Some(buf) = chunk.get_mut(..max_read) else {
            break;
        };
        match src.read(buf) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(n) => {
                if let Some(read_bytes) = chunk.get(..n) {
                    dst.extend_from_slice(read_bytes);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(any(feature = "vaahana-engine", test))]
fn pump_write(dst: &mut UnixStream, buf: &mut Vec<u8>, off: &mut usize) -> io::Result<()> {
    while *off < buf.len() {
        let Some(slice) = buf.get(*off..) else {
            break;
        };
        match dst.write(slice) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "relay write zero")),
            Ok(n) => {
                *off = off.saturating_add(n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if *off >= buf.len() {
        buf.clear();
        *off = 0;
    } else if *off > RELAY_BUF_CAP / 2 {
        buf.drain(..*off);
        *off = 0;
    }
    Ok(())
}

#[cfg(any(feature = "vaahana-engine", test))]
fn pump_discard(src: &mut UnixStream, eof: &mut bool) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    let mut discarded = 0usize;
    while discarded < RELAY_BUF_CAP {
        let max_read = (RELAY_BUF_CAP - discarded).min(chunk.len());
        let Some(buf) = chunk.get_mut(..max_read) else {
            break;
        };
        match src.read(buf) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(n) => {
                discarded = discarded.saturating_add(n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(any(feature = "vaahana-engine", test))]
fn parent_socket_error(parent_sock: &UnixStream) -> String {
    match parent_sock.take_error() {
        Ok(Some(e)) => format!("read parent relay socket: {e}"),
        Ok(None) => "parent relay socket error (POLLERR/POLLNVAL)".to_string(),
        Err(e) => format!("read parent relay socket: {e}"),
    }
}

#[cfg(any(feature = "vaahana-engine", test))]
fn relay_bidirectional(
    guest_conn: &mut UnixStream,
    parent_sock: &mut UnixStream,
    stop_flag: &AtomicBool,
) -> Result<(), String> {
    relay_bidirectional_inner(guest_conn, parent_sock, stop_flag, None)
}

#[cfg(any(feature = "vaahana-engine", test))]
fn relay_bidirectional_inner(
    guest_conn: &mut UnixStream,
    parent_sock: &mut UnixStream,
    stop_flag: &AtomicBool,
    poll_iters: Option<&AtomicU64>,
) -> Result<(), String> {
    guest_conn
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on guest relay socket: {e}"))?;
    parent_sock
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking on parent relay socket: {e}"))?;

    let mut to_parent = Vec::new();
    let mut to_parent_off = 0usize;
    let mut to_guest = Vec::new();
    let mut to_guest_off = 0usize;
    let mut guest_eof = false;
    let mut guest_write_closed = false;
    let mut parent_eof = false;
    let mut guest_hup_backpressured = false;
    let mut parent_hup_backpressured = false;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            // Drain any already-buffered bytes from guest -> parent before shutting down.
            for _ in 0..16 {
                if !guest_eof {
                    match pump_read(guest_conn, &mut to_parent, &mut guest_eof) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                            guest_eof = true;
                        }
                        Err(_) => break,
                    }
                }
                if to_parent_off >= to_parent.len() {
                    break;
                }
                if pump_write(parent_sock, &mut to_parent, &mut to_parent_off).is_err() {
                    break;
                }
                if to_parent_off < to_parent.len() {
                    break;
                }
            }
            break;
        }

        if to_parent.len() < RELAY_BUF_CAP {
            guest_hup_backpressured = false;
        }
        if to_guest.len() < RELAY_BUF_CAP || guest_write_closed {
            parent_hup_backpressured = false;
        }

        let mut guest_ev = 0i16;
        if !guest_eof && to_parent.len() < RELAY_BUF_CAP {
            guest_ev |= libc::POLLIN;
        }
        if !guest_write_closed && to_guest_off < to_guest.len() {
            guest_ev |= libc::POLLOUT;
        }

        let mut parent_ev = 0i16;
        if !parent_eof && (guest_write_closed || to_guest.len() < RELAY_BUF_CAP) {
            parent_ev |= libc::POLLIN;
        }
        if to_parent_off < to_parent.len() {
            parent_ev |= libc::POLLOUT;
        }

        // POSIX `poll(2)` always wakes immediately on `POLLHUP`/`POLLERR` for any fd >= 0
        // even when `events == 0`; set `fd = -1` once an fd has no requested events after
        // EOF or backpressured hangup so `poll(2)` sleeps for `RELAY_POLL_MS`.
        let guest_fd = if guest_ev == 0 && (guest_eof || guest_hup_backpressured) {
            -1
        } else {
            guest_conn.as_raw_fd()
        };
        let parent_fd = if parent_ev == 0 && (parent_eof || parent_hup_backpressured) {
            -1
        } else {
            parent_sock.as_raw_fd()
        };

        let mut pfds = [
            libc::pollfd {
                fd: guest_fd,
                events: guest_ev,
                revents: 0,
            },
            libc::pollfd {
                fd: parent_fd,
                events: parent_ev,
                revents: 0,
            },
        ];

        if let Some(counter) = poll_iters {
            counter.fetch_add(1, Ordering::Release);
        }

        // SAFETY: `pfds` is a valid stack array of 2 `libc::pollfd` structs.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, RELAY_POLL_MS) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = guest_conn.shutdown(Shutdown::Both);
            let _ = parent_sock.shutdown(Shutdown::Both);
            return Err(format!("poll worker relay: {err}"));
        }

        if (pfds[0].revents & libc::POLLNVAL) != 0 {
            let _ = guest_conn.shutdown(Shutdown::Both);
            let _ = parent_sock.shutdown(Shutdown::Both);
            return Err("guest relay socket error (POLLNVAL)".to_string());
        }
        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 && !guest_eof {
            if to_parent.len() < RELAY_BUF_CAP {
                match pump_read(guest_conn, &mut to_parent, &mut guest_eof) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                        // Guest closed with unread host->guest bytes (e.g. TAG_APPEARANCE/ACK).
                        // Flush any buffered `to_parent` bytes cleanly before shutting down write.
                        guest_eof = true;
                    }
                    Err(e) => {
                        let _ = guest_conn.shutdown(Shutdown::Both);
                        let _ = parent_sock.shutdown(Shutdown::Both);
                        return Err(format!("read guest relay socket: {e}"));
                    }
                }
            } else if (pfds[0].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                // `to_parent` is full and `POLLIN` was not requested; park `guest_conn`
                // until `to_parent` drains so queued guest bytes are neither truncated
                // nor polled in a busy-spin.
                guest_hup_backpressured = true;
            }
        }

        // Parent bridge socket errors are always fail-closed, even when `guest_write_closed`
        // is set or `to_guest` is at `RELAY_BUF_CAP`.
        if (pfds[1].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            let msg = parent_socket_error(parent_sock);
            let _ = guest_conn.shutdown(Shutdown::Both);
            let _ = parent_sock.shutdown(Shutdown::Both);
            return Err(msg);
        }
        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP)) != 0 && !parent_eof {
            if guest_write_closed {
                if let Err(e) = pump_discard(parent_sock, &mut parent_eof) {
                    let _ = guest_conn.shutdown(Shutdown::Both);
                    let _ = parent_sock.shutdown(Shutdown::Both);
                    return Err(format!("read parent relay socket: {e}"));
                }
            } else if to_guest.len() < RELAY_BUF_CAP {
                if let Err(e) = pump_read(parent_sock, &mut to_guest, &mut parent_eof) {
                    let _ = guest_conn.shutdown(Shutdown::Both);
                    let _ = parent_sock.shutdown(Shutdown::Both);
                    return Err(format!("read parent relay socket: {e}"));
                }
            } else if (pfds[1].revents & libc::POLLHUP) != 0 {
                // `to_guest` is full and `POLLIN` was not requested; query `SO_ERROR` first
                // so a queued `ECONNRESET` fails closed immediately rather than being masked
                // behind backpressure, and otherwise park `parent_sock` until `to_guest` drains.
                match parent_sock.take_error() {
                    Ok(Some(e)) | Err(e) => {
                        let _ = guest_conn.shutdown(Shutdown::Both);
                        let _ = parent_sock.shutdown(Shutdown::Both);
                        return Err(format!("read parent relay socket: {e}"));
                    }
                    Ok(None) => {
                        parent_hup_backpressured = true;
                    }
                }
            }
        }

        if to_parent_off < to_parent.len() {
            if let Err(e) = pump_write(parent_sock, &mut to_parent, &mut to_parent_off) {
                let _ = guest_conn.shutdown(Shutdown::Both);
                let _ = parent_sock.shutdown(Shutdown::Both);
                return Err(format!("write parent relay socket: {e}"));
            }
        }
        if !guest_write_closed && to_guest_off < to_guest.len() {
            match pump_write(guest_conn, &mut to_guest, &mut to_guest_off) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    // Guest stopped reading; drop remaining host->guest bytes while still
                    // draining `parent_sock` (to detect EOF/reset) and flushing `to_parent`.
                    guest_write_closed = true;
                    to_guest.clear();
                    to_guest_off = 0;
                }
                Err(e) => {
                    let _ = guest_conn.shutdown(Shutdown::Both);
                    let _ = parent_sock.shutdown(Shutdown::Both);
                    return Err(format!("write guest relay socket: {e}"));
                }
            }
        }

        if guest_eof && to_parent_off >= to_parent.len() {
            let _ = parent_sock.shutdown(Shutdown::Write);
            break;
        }
        if parent_eof && (guest_write_closed || to_guest_off >= to_guest.len()) {
            let _ = guest_conn.shutdown(Shutdown::Write);
            break;
        }
    }

    let _ = guest_conn.shutdown(Shutdown::Both);
    let _ = parent_sock.shutdown(Shutdown::Both);
    Ok(())
}

#[cfg(test)]
mod relay_tests {
    use super::{relay_bidirectional, relay_bidirectional_inner, RELAY_BUF_CAP};
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::{Duration, Instant};

    fn wait_until_iters_at_least(iters: &AtomicU64, target: u64, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while iters.load(Ordering::Acquire) < target {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for relay poll_iters >= {target} (stuck at {})",
                iters.load(Ordering::Acquire)
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn saturate_parent_to_guest_buffer(parent_peer: &mut UnixStream, iters: &AtomicU64) -> usize {
        parent_peer.set_nonblocking(true).unwrap();
        let chunk = [0x7Au8; 16 * 1024];
        let mut total_written = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stalled_from_iter: Option<u64> = None;

        loop {
            assert!(
                Instant::now() < deadline,
                "timed out saturating parent->guest relay buffer (wrote {total_written} bytes)"
            );
            match parent_peer.write(&chunk) {
                Ok(0) => panic!("unexpected zero write while saturating parent_peer"),
                Ok(n) => {
                    total_written += n;
                    stalled_from_iter = None;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let cur = iters.load(Ordering::Acquire);
                    let start_iter = *stalled_from_iter.get_or_insert(cur);
                    if total_written > RELAY_BUF_CAP && cur.saturating_sub(start_iter) >= 3 {
                        return total_written;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("write parent_peer while saturating buffer: {e}"),
            }
        }
    }

    fn wait_until_unread_bytes_queued(sock: &UnixStream, expected_len: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut peek = vec![0u8; expected_len];
        loop {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for {expected_len} unread bytes in socket recv buffer"
            );
            let remain_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(50) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: sock.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid stack-allocated `libc::pollfd` of length 1.
            let rc = unsafe { libc::poll(&mut pfd, 1, remain_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll socket: {err}");
            }
            if rc == 0 {
                continue;
            }
            // SAFETY: `peek` is a valid writable buffer of `expected_len` bytes;
            // `MSG_PEEK | MSG_DONTWAIT` inspects queued bytes without consuming them.
            let n = unsafe {
                libc::recv(
                    sock.as_raw_fd(),
                    peek.as_mut_ptr().cast::<libc::c_void>(),
                    peek.len(),
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                ) {
                    continue;
                }
                panic!("recv(MSG_PEEK) on socket: {err}");
            }
            if (n as usize) >= expected_len {
                return;
            }
        }
    }

    #[test]
    fn relay_handles_guest_connreset_with_unread_host_bytes_and_flushes_guest_frame() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        parent_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        parent_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let stop = AtomicBool::new(false);
        let relay = thread::spawn(move || {
            relay_bidirectional(&mut relay_guest, &mut relay_parent, &stop)
        });

        // Parent sends a 22-byte host->guest TAG_APPEARANCE-sized record; wait until
        // it sits unread in `guest_peer`'s kernel receive buffer.
        let host_record = [0x84u8; 22];
        parent_peer.write_all(&host_record).unwrap();
        parent_peer.flush().unwrap();
        wait_until_unread_bytes_queued(&guest_peer, host_record.len());

        // Guest writes a frame and drops WITHOUT reading `host_record`, triggering ECONNRESET
        // on `relay_guest` once its written payload is drained.
        let guest_payload = b"FEN1_GUEST_FINAL_FRAME_PAYLOAD";
        guest_peer.write_all(guest_payload).unwrap();
        guest_peer.flush().unwrap();
        drop(guest_peer);

        let mut received = Vec::new();
        parent_peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, guest_payload);
        assert_eq!(relay.join().unwrap(), Ok(()));
    }

    #[test]
    fn relay_handles_guest_write_broken_pipe_and_still_flushes_guest_to_parent() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        parent_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        parent_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        // Guest shuts down its read half first, then parent queues 4 KiB host->guest bytes
        // into `relay_parent`'s kernel buffer before guest writes its payload. When the relay
        // pumps both sockets, `pump_write(guest_conn)` hits `BrokenPipe` while the buffered
        // guest->parent payload must still be flushed intact.
        let guest_payload = b"FEN1_BUFFERED_BEFORE_EPIPE";
        guest_peer.shutdown(Shutdown::Read).unwrap();
        parent_peer.write_all(&[0x55u8; 4096]).unwrap();
        parent_peer.flush().unwrap();
        guest_peer.write_all(guest_payload).unwrap();
        guest_peer.flush().unwrap();

        let stop = AtomicBool::new(false);
        let relay = thread::spawn(move || {
            relay_bidirectional(&mut relay_guest, &mut relay_parent, &stop)
        });

        let mut got = vec![0u8; guest_payload.len()];
        parent_peer.read_exact(&mut got).unwrap();
        assert_eq!(got, guest_payload);

        // Close guest write half; relay sees guest EOF and exits cleanly with Ok(()).
        drop(guest_peer);
        let mut tail = Vec::new();
        parent_peer.read_to_end(&mut tail).unwrap();
        assert!(tail.is_empty());
        assert_eq!(relay.join().unwrap(), Ok(()));
    }

    #[test]
    fn relay_fails_closed_on_parent_write_error() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (parent_peer, mut relay_parent) = UnixStream::pair().unwrap();

        // Drop parent before guest sends data -> relay's write to `parent_sock` must fail closed.
        drop(parent_peer);
        guest_peer.write_all(b"GUEST_TO_DEAD_PARENT").unwrap();
        guest_peer.flush().unwrap();

        let stop = AtomicBool::new(false);
        let res = relay_bidirectional(&mut relay_guest, &mut relay_parent, &stop);
        let err = res.expect_err("parent socket write error must fail closed");
        assert!(
            err.contains("write parent relay socket") || err.contains("read parent relay socket"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn relay_fails_closed_on_parent_connreset_after_guest_write_closed() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        guest_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        parent_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        // Force `guest_write_closed = true` on tick 1: guest closes its read half and
        // parent queues bytes before spawning the relay.
        guest_peer.shutdown(Shutdown::Read).unwrap();
        parent_peer.write_all(&[0x42u8; 64]).unwrap();
        parent_peer.flush().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_relay = Arc::clone(&stop);
        let iters = Arc::new(AtomicU64::new(0));
        let iters_relay = Arc::clone(&iters);
        let relay = thread::spawn(move || {
            relay_bidirectional_inner(
                &mut relay_guest,
                &mut relay_parent,
                &stop_relay,
                Some(&iters_relay),
            )
        });

        // Tick 2 starts only after tick 1 has read parent's 64 bytes and hit BrokenPipe
        // writing to `guest_conn` (`guest_write_closed = true`).
        wait_until_iters_at_least(&iters, 2, Duration::from_secs(2));

        // Queue unread guest->parent bytes in `parent_peer`, then drop `parent_peer`
        // without reading so the kernel delivers `ECONNRESET` / `POLLERR` on `relay_parent`.
        let unread_payload = b"UNREAD_IN_PARENT18";
        guest_peer.write_all(unread_payload).unwrap();
        guest_peer.flush().unwrap();
        wait_until_unread_bytes_queued(&parent_peer, unread_payload.len());
        drop(parent_peer);

        let res = relay.join().unwrap();
        let err = res.expect_err("parent ECONNRESET after guest_write_closed must fail closed");
        assert!(
            err.contains("parent relay socket"),
            "expected parent relay socket error, got: {err}"
        );
    }

    #[test]
    fn relay_fails_closed_on_parent_connreset_when_to_guest_buffer_full() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        guest_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_relay = Arc::clone(&stop);
        let iters = Arc::new(AtomicU64::new(0));
        let iters_relay = Arc::clone(&iters);
        let relay = thread::spawn(move || {
            relay_bidirectional_inner(
                &mut relay_guest,
                &mut relay_parent,
                &stop_relay,
                Some(&iters_relay),
            )
        });

        // Saturate `guest_conn` and `to_guest` (`RELAY_BUF_CAP`) while `guest_peer` does not read.
        let written = saturate_parent_to_guest_buffer(&mut parent_peer, &iters);
        assert!(written > RELAY_BUF_CAP);

        // Queue unread bytes in `parent_peer` and drop it so `relay_parent` sees `ECONNRESET`
        // while `to_guest` is completely full.
        let unread_payload = b"UNREAD_FULL_BUF!";
        guest_peer.write_all(unread_payload).unwrap();
        guest_peer.flush().unwrap();
        wait_until_unread_bytes_queued(&parent_peer, unread_payload.len());
        drop(parent_peer);

        let res = relay.join().unwrap();
        let err = res.expect_err("parent ECONNRESET while to_guest is full must fail closed");
        assert!(
            err.contains("parent relay socket"),
            "expected parent relay socket error, got: {err}"
        );
    }

    #[test]
    fn relay_exits_cleanly_without_spinning_on_parent_hup_after_guest_write_closed() {
        let (guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        parent_peer
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        guest_peer.shutdown(Shutdown::Read).unwrap();
        parent_peer.write_all(&[0x42u8; 64]).unwrap();
        parent_peer.flush().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_relay = Arc::clone(&stop);
        let iters = Arc::new(AtomicU64::new(0));
        let iters_relay = Arc::clone(&iters);
        let (tx, rx) = mpsc::channel();
        let relay = thread::spawn(move || {
            let res = relay_bidirectional_inner(
                &mut relay_guest,
                &mut relay_parent,
                &stop_relay,
                Some(&iters_relay),
            );
            let _ = tx.send(res);
        });

        // Wait until tick 1 sets `guest_write_closed = true`.
        wait_until_iters_at_least(&iters, 2, Duration::from_secs(2));

        // Cleanly close `parent_peer` (POLLHUP without POLLERR) while keeping `guest_peer`
        // open and idle and WITHOUT setting `stop`.
        let start = Instant::now();
        drop(parent_peer);

        let res = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(res) => res,
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = relay.join();
                panic!(
                    "relay hung/busy-spun on parent POLLHUP after guest_write_closed (iters={})",
                    iters.load(Ordering::Acquire)
                );
            }
        };
        let elapsed = start.elapsed();
        relay.join().unwrap();
        drop(guest_peer);

        assert_eq!(res, Ok(()));
        assert!(
            elapsed < Duration::from_secs(1),
            "expected prompt clean exit, took {elapsed:?}"
        );
        let total_iters = iters.load(Ordering::Acquire);
        assert!(
            total_iters < 50,
            "unexpectedly high poll iteration count ({total_iters}) on clean parent HUP"
        );
    }

    #[test]
    fn relay_does_not_busy_spin_on_parent_hup_when_to_guest_buffer_full() {
        let (guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_relay = Arc::clone(&stop);
        let iters = Arc::new(AtomicU64::new(0));
        let iters_relay = Arc::clone(&iters);
        let relay = thread::spawn(move || {
            relay_bidirectional_inner(
                &mut relay_guest,
                &mut relay_parent,
                &stop_relay,
                Some(&iters_relay),
            )
        });

        let written = saturate_parent_to_guest_buffer(&mut parent_peer, &iters);
        assert!(written > RELAY_BUF_CAP);

        // Cleanly close `parent_peer` (POLLHUP without POLLERR) while `to_guest` is full
        // and `guest_peer` remains open and paused.
        let before_drop = iters.load(Ordering::Acquire);
        drop(parent_peer);

        // Wait for the POLLHUP tick to park `parent_sock`.
        wait_until_iters_at_least(&iters, before_drop + 2, Duration::from_secs(1));

        let sample_start = iters.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(150));
        let sample_end = iters.load(Ordering::Acquire);
        let delta = sample_end.saturating_sub(sample_start);

        stop.store(true, Ordering::Release);
        let res = relay.join().unwrap();
        drop(guest_peer);

        assert_eq!(res, Ok(()));
        assert!(
            delta <= 25,
            "relay busy-spun on parent POLLHUP while to_guest was full: {delta} polls in 150 ms"
        );
    }

    #[test]
    fn relay_delivers_remaining_parent_bytes_after_parent_hup_backpressure_drains() {
        let (mut guest_peer, mut relay_guest) = UnixStream::pair().unwrap();
        let (mut parent_peer, mut relay_parent) = UnixStream::pair().unwrap();
        guest_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_relay = Arc::clone(&stop);
        let iters = Arc::new(AtomicU64::new(0));
        let iters_relay = Arc::clone(&iters);
        let relay = thread::spawn(move || {
            relay_bidirectional_inner(
                &mut relay_guest,
                &mut relay_parent,
                &stop_relay,
                Some(&iters_relay),
            )
        });

        let written = saturate_parent_to_guest_buffer(&mut parent_peer, &iters);
        assert!(written > RELAY_BUF_CAP);

        let before_drop = iters.load(Ordering::Acquire);
        drop(parent_peer);
        wait_until_iters_at_least(&iters, before_drop + 2, Duration::from_secs(1));

        // Verify zero busy-spin while parked, then resume reading on `guest_peer` and
        // assert every single queued byte is delivered intact without truncation.
        let parked_start = iters.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(40));
        let parked_delta = iters.load(Ordering::Acquire).saturating_sub(parked_start);
        assert!(
            parked_delta <= 10,
            "busy-spun while parked on parent POLLHUP: {parked_delta} polls in 40 ms"
        );

        let mut received = Vec::with_capacity(written);
        guest_peer.read_to_end(&mut received).unwrap();
        assert_eq!(received.len(), written);
        assert!(received.iter().all(|&b| b == 0x7A));
        assert_eq!(relay.join().unwrap(), Ok(()));
    }
}

